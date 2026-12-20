//! `client`: the in-terminal client (spec 9; owner: WP-TUIC).
//!
//! `<session binary> client attach|new [OPTIONS] [-- ARGV…]`, run by the
//! launcher's `attach` and `new` (spec 8.1). The words are parsed with the
//! launcher's own parser (`crabitty_core::launch::parse_session_command`),
//! so both agree; `new -d` and `--window` never reach the client. The
//! process the user started is the **guardian**
//! (`crabitty_tui::app::term::guard`): it re-runs this command as its
//! child on the same terminal and restores the terminal if the child dies
//! by a signal. The child connects (local socket or SSH stdio), checks
//! nesting (spec 8.3, `ctl::run::attach_nesting`), attaches, and runs the
//! client (`crabitty_tui::app::run`). Exit statuses are spec 8.4's
//! (`crabitty_core::launch::exit_code`).
//!
//! This module also adapts an attached session (`core::session::
//! SessionLink`) to the client's own link seam (`crabitty_tui::app::
//! ClientLink`): intents from the client's commands, the client's updates
//! from the link's. The seam stays: the terminal client's crate does not
//! link the protocol crates.

use std::ffi::OsString;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use crabitty_core::Waker;
use crabitty_core::launch::{AttachSession, SessionCommand, exit_code, parse_session_command};
use crabitty_core::layout::PaneId;
use crabitty_core::session::{
    CallRefused, ClientAnswer, IntentId, Presence, SessionInfoView, SessionLink, SessionUpdate,
    StatsSpec, move_in_older,
};
use crabitty_session_client::{ClientError, TreeAnswer};
use crabitty_session_proto::ids;
use crabitty_session_proto::intent::{
    Axis as WAxis, Dir, Intent, IntentOutcome, Launch, ParkReason, RestoreHow as WRestoreHow,
    TaskSelector,
};
use crabitty_session_proto::layout::JobStateDoc;
use crabitty_session_proto::move_in::{MoveOutcome, MoveWhat};
use crabitty_session_proto::msg::{
    Area, AttachParams, ClientKind, ClipboardKind, ConfirmChoice, ControlMsg, Role, SessionInfo,
    SessionTarget, Subscription, ViewMode,
};
use crabitty_session_proto::overview::TreeSession;
use crabitty_tui::app::link::{
    Answer, AppPane, Choice, ClientLink, Cmd, EndAllEntry, EndAllReport, MoveAnswer, MoveOut,
    MoveSource, Outcome, RestoreHow, Update, ViewCard, ViewFacts, ViewJob, ViewLayout, ViewTab,
};
use crabitty_tui::app::{Exit, RunOptions, term};

use crate::ctl::port::{Port, exit_for, message_for};

/// The client's command: `attach` (not `--window`) or `new` (not `-d`,
/// not `--window`).
/// The refusal of `new --size` or `--on-exit` without `-d`.
pub(crate) const ATTACHING_NEW_OPTIONS: &str = "new: --size and --on-exit are for a session \
     started without attaching: start it with new -d, then attach to it";

fn command(args: &[OsString]) -> Result<SessionCommand, String> {
    let cmd = match parse_session_command(args) {
        Some(Ok(c)) => c,
        Some(Err(e)) => return Err(e.0),
        None => return Err("not an attach or new command".into()),
    };
    match &cmd {
        SessionCommand::Attach(a) if !a.window => Ok(cmd),
        // A session's fixed size and the end of its panes are given when it
        // starts without attaching; an attaching `new` refuses them.
        SessionCommand::New(n) if n.size.is_some() || n.on_exit.is_some() => {
            Err(ATTACHING_NEW_OPTIONS.into())
        }
        SessionCommand::New(n) if !n.detached && !n.window => Ok(cmd),
        SessionCommand::TmuxAttach { window: false, .. } => Ok(cmd),
        _ => Err(format!(
            "`{}` is not a command of the terminal client",
            cmd.name()
        )),
    }
}

pub(crate) fn main(args: &[OsString]) -> ExitCode {
    let mut cmd = match command(args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{}: {e}", crabitty_brand::SESSION_BINARY_NAME);
            return ExitCode::from(exit_code::USAGE);
        }
    };
    if std::env::var_os(term::guarded_variable()).is_none() {
        return guardian(args);
    }
    let sources = crabitty_config::Sources::platform_default(None);
    loop {
        // Read again for every attach: after the session picker the next
        // session starts from the file as it is now. While attached the
        // client follows the file itself (`RunOptions::watch`).
        let config = match crabitty_config::load(&sources) {
            Ok(l) => l.config,
            Err(r) => {
                for d in r.diagnostics.iter().take(3) {
                    eprintln!("{}: config: {d}", crabitty_brand::SESSION_BINARY_NAME);
                }
                crabitty_config::Config::default()
            }
        };
        // The exit status of a failed connect (spec 8.4), set by `connect`.
        let failed: Arc<Mutex<Option<u8>>> = Arc::new(Mutex::new(None));
        let connect: crabitty_tui::app::run::Connect = {
            let cmd = cmd.clone();
            let cfg = config.clone();
            let failed = failed.clone();
            Box::new(move |broker, waker| {
                attach(&cmd, &cfg, &broker, waker).map_err(|(code, m)| {
                    *failed
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(code);
                    m
                })
            })
        };
        let exit = crabitty_tui::app::run(
            RunOptions {
                config,
                watch: Some(sources.clone()),
                warning: None,
                guarded: true,
            },
            connect,
        );
        if let Exit::Switch(name) = &exit {
            // The session picker (spec 9.4): attach the picked session of
            // the same daemon, with the same role and view.
            cmd = switch_to(&cmd, name);
            continue;
        }
        let failed = *failed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        return report(&exit, failed);
    }
}

/// The command that attaches `name` after the picker chose it.
fn switch_to(cmd: &SessionCommand, name: &str) -> SessionCommand {
    let (host, read_only, independent, nested, paired, via, of) = match cmd {
        SessionCommand::Attach(a) => (
            a.host.clone(),
            a.read_only,
            a.independent,
            a.nested,
            a.paired.clone(),
            a.via,
            a.of.clone(),
        ),
        SessionCommand::New(n) => (
            n.host.clone(),
            n.read_only,
            false,
            n.nested,
            None,
            None,
            None,
        ),
        _ => (None, false, false, false, None, None, None),
    };
    SessionCommand::Attach(AttachSession {
        target: Some(name.to_owned()),
        host,
        read_only,
        detach_others: false,
        independent,
        window: false,
        nested,
        paired,
        via,
        of,
    })
}

/// The process exit status for how the client stopped (spec 8.4): 0 on
/// detach, the last pane's code when the session ended, the connect
/// failure's status, else 1.
fn exit_status(exit: &Exit, failed: Option<u8>) -> u8 {
    match exit {
        Exit::Detached | Exit::Switch(_) | Exit::Removed(_) | Exit::Away(_) => exit_code::SUCCESS,
        Exit::SessionEnded(_) => exit.code(),
        Exit::Failed(_) => failed.unwrap_or(exit_code::FAILURE),
        Exit::Closed(_) => exit_code::FAILURE,
    }
}

fn report(exit: &Exit, failed: Option<u8>) -> ExitCode {
    if let Some(m) = exit.message() {
        eprintln!("{}: {m}", crabitty_brand::SESSION_BINARY_NAME);
    }
    ExitCode::from(exit_status(exit, failed))
}

/// The guardian: re-runs this command as its child and restores the
/// terminal if the child is killed.
fn guardian(args: &[OsString]) -> ExitCode {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        eprintln!(
            "{}: the terminal client needs a terminal on standard input and output (spec 8.3: use -d or --window)",
            crabitty_brand::SESSION_BINARY_NAME
        );
        return ExitCode::FAILURE;
    }
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("{}: {e}", crabitty_brand::SESSION_BINARY_NAME);
            return ExitCode::FAILURE;
        }
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("client").args(args);
    match term::guard(cmd) {
        Ok(status) => ExitCode::from(term::passed_on(&status)),
        Err(e) => {
            eprintln!(
                "{}: cannot set up the terminal: {e}",
                crabitty_brand::SESSION_BINARY_NAME
            );
            ExitCode::FAILURE
        }
    }
}

/// A connection before its attach, as the control commands' [`Port`] (for
/// `ctl::run::attach_nesting`).
struct ConnPort<'a>(&'a mut crabitty_session_client::Connection);

impl Port for ConnPort<'_> {
    fn list(&mut self, dormant: bool) -> Result<Vec<SessionInfo>, ClientError> {
        self.0.list(dormant)
    }

    fn control(&mut self, c: ControlMsg) -> Result<ControlMsg, ClientError> {
        self.0.control(c)
    }

    fn next_event(&mut self) -> Result<Option<String>, ClientError> {
        Err(ClientError::Unsupported(
            "events on an attaching connection",
        ))
    }

    fn daemon_epoch(&self) -> u64 {
        self.0.server().daemon_epoch
    }
}

/// `-c DIR` of `new`: a local daemon resolves a relative path in its own
/// directory, so it is made ours; a remote host's path stays as written
/// (as `ctl new -d` does).
fn new_cwd(n: &crabitty_core::launch::NewSession) -> Result<Option<String>, String> {
    let cwd = match &n.cwd {
        Some(d) if n.host.is_none() && d.is_relative() => {
            Some(std::env::current_dir().map_or_else(|_| d.clone(), |base| base.join(d)))
        }
        other => other.clone(),
    };
    cwd.map(|d| {
        d.into_os_string()
            .into_string()
            .map_err(|_| "-c: the directory is not UTF-8".to_owned())
    })
    .transpose()
}

/// The askpass of `ssh` (spec 7.2): an endpoint under the runtime
/// directory whose prompts go to `broker` (before the alternate screen on
/// the plain terminal, during it in the status line), and this executable
/// as the helper. `None` (no runtime directory, Windows, the endpoint
/// cannot be opened): `ssh` runs in batch mode.
fn ssh_askpass(
    broker: &crabitty_tui::app::prompt::PromptBroker,
) -> Option<crate::askpass::SshAskpass> {
    let runtime = crabitty_config::dirs::AppDirs::from_env()?.runtime?;
    let helper = std::env::current_exe().ok()?;
    crate::askpass::start(broker, &runtime, helper).ok()
}

/// The dial target of the paired daemon named `name` in
/// `<device_dir>/daemons.json` (supporter-services 6.5, 16): direct to its
/// first endpoint, or through its broker route (the ticket the local
/// daemon stored at pairing); `via` `None` prefers direct.
pub(crate) fn paired_target(
    device_dir: &std::path::Path,
    name: &str,
    via: Option<crabitty_core::launch::PairedVia>,
) -> Result<crabitty_session_proto::msg::DialTarget, String> {
    use crabitty_core::launch::PairedVia;
    use crabitty_session_proto::msg::DialTarget;
    let file = device_dir.join(crabitty_sessiond::dial::KNOWN_FILE);
    let known = crabitty_pairing::KnownDaemons::load(&file)
        .map_err(|e| format!("the paired-hosts file: {e}"))?;
    let mut hits = known.daemons.iter().filter(|d| d.name == name);
    let d = hits
        .next()
        .ok_or_else(|| format!("no paired host is named {name:?} (pair with it first)"))?;
    if hits.next().is_some() {
        return Err(format!("more than one paired host is named {name:?}"));
    }
    let key = d.key.sec1().to_vec();
    let direct = || {
        d.endpoints.first().map(|e| DialTarget::Tls {
            addr: e.clone(),
            daemon_key: key.clone(),
        })
    };
    let hosted = || {
        d.broker.as_ref().map(|(url, rid)| DialTarget::Broker {
            url: url.clone(),
            routing_id: *rid,
            daemon_key: key.clone(),
            ticket: Vec::new(),
        })
    };
    match via {
        Some(PairedVia::Direct) => {
            direct().ok_or_else(|| format!("{name:?} has no direct endpoint"))
        }
        Some(PairedVia::Hosted) => {
            hosted().ok_or_else(|| format!("{name:?} has no tunnel service route"))
        }
        None => direct().or_else(hosted).ok_or_else(|| {
            format!("{name:?} has neither a direct address nor a tunnel service route")
        }),
    }
}

/// Connects, checks nesting and the target, and attaches. `Err` carries
/// the exit status of spec 8.4 and the message.
fn attach(
    cmd: &SessionCommand,
    cfg: &crabitty_config::Config,
    broker: &crabitty_tui::app::prompt::PromptBroker,
    waker: Arc<dyn Waker>,
) -> Result<Box<dyn ClientLink>, (u8, String)> {
    use crabitty_session_client::{AttachKind, AttachRequest, Connection, HelloOptions, Timing};
    use crabitty_session_transport as tr;
    let fail = |e: &ClientError| (exit_for(e), message_for(e));
    if let SessionCommand::TmuxAttach { host, session, .. } = cmd {
        return attach_tmux(host.as_deref(), session.as_deref(), cfg, broker, waker);
    }
    let host = cmd.host();
    let host_cfg = host.and_then(|h| cfg.session.host.get(h));
    let hello = HelloOptions {
        client_kind: ClientKind::Tui,
        features: crabitty_session_proto::features::OFFERED,
        max_frame: crabitty_session_proto::DEFAULT_MAX_FRAME,
        app_version: crabitty_brand::VERSION_TEXT.into(),
        resume: false,
    };
    let paired = match cmd {
        SessionCommand::Attach(a) => a.paired.as_deref().map(|n| (n, a.via)),
        _ => None,
    };
    let of = match cmd {
        SessionCommand::Attach(a) => a.of.as_deref(),
        _ => None,
    };
    // How the client reaches the same daemon again on a connection of its
    // own (the tree a bring-here names its source in, ending every
    // session); none for another account's session.
    let (mut conn, endpoint, reach) = match host {
        // `attach --of OWNER`: the owner's shared socket, never starting a
        // daemon; every failure before the hello is one refusal.
        None if of.is_some() => {
            let owner = of.unwrap_or_default();
            let conn = crate::guest::connect(
                owner,
                &tr::share::base(),
                &crabitty_config::sharing::Lookup::system(),
                hello,
            )?;
            (conn, None, None)
        }
        // `attach -D NAME` (supporter-services 6.5, 16): through the local
        // daemon's `Dial`, never starting it.
        None if paired.is_some() => {
            let (name, via) = paired.unwrap_or_default();
            let dirs = crabitty_config::dirs::AppDirs::from_env().ok_or((
                exit_code::FAILURE,
                "no home directory to find the session daemon in".to_owned(),
            ))?;
            let target = paired_target(&dirs.state.join("device"), name, via)
                .map_err(|m| (exit_code::FAILURE, m))?;
            let local =
                tr::Endpoint::from_env_or(&dirs).map_err(|e| fail(&ClientError::Transport(e)))?;
            let dialer: Arc<dyn crabitty_session_client::Dialer> =
                Arc::new(crabitty_session_client::DialDialer { local, target });
            let conn =
                Connection::dial(dialer.clone(), hello, Timing::default()).map_err(|e| fail(&e))?;
            (conn, None, Some(Reach::Dial(dialer)))
        }
        None => {
            let dirs = crabitty_config::dirs::AppDirs::from_env().ok_or((
                exit_code::FAILURE,
                "no home directory to find the session daemon in".to_owned(),
            ))?;
            let e =
                tr::Endpoint::from_env_or(&dirs).map_err(|e| fail(&ClientError::Transport(e)))?;
            let exe = std::env::current_exe().map_err(|e| (exit_code::FAILURE, e.to_string()))?;
            let t = tr::connect_local(
                &e,
                tr::Autostart::Spawn {
                    session_binary: exe,
                },
            )
            .map_err(|e| fail(&ClientError::Transport(e)))?;
            let reach = Reach::Local(e.clone());
            (
                Connection::open(t, hello).map_err(|e| fail(&e))?,
                Some(e.path),
                Some(reach),
            )
        }
        Some(alias) => {
            // With an askpass `ssh` runs without batch mode; the endpoint
            // lives in the dialer, so it outlives this connect and serves
            // every reconnect's prompts too, and the hello timer waits
            // while the user answers.
            let dialer: Arc<dyn crabitty_session_client::Dialer> =
                Arc::new(crate::askpass::SshDialer::new(
                    alias.to_owned(),
                    host_cfg.and_then(|h| h.remote_command.clone()),
                    ssh_askpass(broker),
                    tr::SshOptions::default(),
                ));
            let conn =
                Connection::dial(dialer.clone(), hello, Timing::default()).map_err(|e| fail(&e))?;
            (conn, None, Some(Reach::Dial(dialer)))
        }
    };
    // `attach -t NAME` where NAME is an open window that is not a session
    // yet: the window becomes a session and stays open, and that session
    // is attached.
    let handed = match endpoint {
        Some(_) => {
            crate::ctl::run::attach_window(cmd, &mut ConnPort(&mut conn), &crate::ctl::gui::Live)?
                .map(|session| match cmd {
                    SessionCommand::Attach(a) => SessionCommand::Attach(AttachSession {
                        target: Some(session),
                        ..a.clone()
                    }),
                    other => other.clone(),
                })
        }
        None => None,
    };
    let cmd = handed.as_ref().unwrap_or(cmd);
    // Spec 8.2 and 8.3: the target resolves (exit 3 when it does not), and
    // inside a session pane attaching to the same session is refused and
    // to another one warned about.
    let mut said = Vec::new();
    let checked = {
        let mut out = std::io::sink();
        let mut ask = |_: &str| false;
        let mut stdin = std::io::empty();
        let mut con = crate::ctl::run::Console {
            out: &mut out,
            err: &mut said,
            interactive: false,
            ask: &mut ask,
            stdin: &mut stdin,
            now_ms: 0,
            inside: std::env::var_os(crabitty_core::env::session_variable())
                .and_then(|v| crabitty_core::env::SessionEnv::parse(&v)),
            cwd: None,
        };
        crate::ctl::run::attach_nesting(
            cmd,
            &mut ConnPort(&mut conn),
            endpoint.as_deref(),
            &mut con,
        )
    };
    let said = String::from_utf8_lossy(&said).trim().to_owned();
    let target = checked.map_err(|code| (code, said.clone()))?;
    let (read_only, independent, detach_others) = match cmd {
        SessionCommand::Attach(a) => (a.read_only, a.independent, a.detach_others),
        SessionCommand::New(n) => (n.read_only, false, false),
        _ => (false, false, false),
    };
    let read_only = read_only || host_cfg.is_some_and(|h| h.read_only);
    let (cols, rows) = term::size().unwrap_or((80, 24));
    let params = AttachParams {
        role: if read_only {
            Role::ReadOnly
        } else {
            Role::ReadWrite
        },
        view: if independent {
            ViewMode::Independent
        } else {
            ViewMode::Follow
        },
        // The status line takes a row; the client reports its exact area
        // with its first frame.
        area: Area {
            cols,
            rows: rows.saturating_sub(1).max(1),
        },
        cell_px: (0, 0),
        subscribe: match cfg.session.subscribe {
            crabitty_config::remote::Subscribe::All => Subscription::All,
            crabitty_config::remote::Subscribe::Visible => Subscription::Visible,
        },
        presence: crabitty_session_proto::msg::Presence {
            focused: true,
            ..Default::default()
        },
        // Replaced by a random token (spec 3.4).
        resume_token: [0; 16],
        resume: None,
    };
    let kind = match cmd {
        SessionCommand::New(n) => AttachKind::New {
            name: n.name.clone(),
            launch: Launch {
                profile: n.profile.clone(),
                cwd: new_cwd(n).map_err(|m| (exit_code::USAGE, m))?,
                // The launcher checked that every word is UTF-8.
                argv: (!n.command.is_empty()).then(|| {
                    n.command
                        .iter()
                        .map(|a| a.to_string_lossy().into_owned())
                        .collect()
                }),
            },
            size: None,
        },
        _ => AttachKind::Existing(target.map_or(SessionTarget::MostRecent, SessionTarget::Id)),
    };
    // A window could show this session only when it is one of this
    // user's usual session service on this machine, reached directly: the
    // window instance attaches through that service, not through the one
    // an environment variable named for this command.
    let door = endpoint
        .as_ref()
        .is_some_and(|used| {
            crabitty_config::dirs::AppDirs::from_env()
                .and_then(|d| tr::Endpoint::for_user(&d).ok())
                .is_some_and(|usual| &usual.path == used)
        })
        .then(|| Door {
            gui: Arc::new(crate::ctl::gui::Live),
            read_only,
            independent,
            waker: waker.clone(),
        });
    let session = conn
        .attach(
            AttachRequest {
                kind,
                params,
                detach_others,
            },
            waker.clone(),
        )
        .map_err(|e| fail(&e))?;
    // The History screen reads the audit log of this attachment's daemon
    // only on the owner's own connection: this machine's daemon (then the
    // client runs on its computer as its account, and that computer's
    // windows are read too) or a daemon reached over ssh; never another
    // account's session or a paired device.
    let history_place = match &reach {
        _ if of.is_some() || paired.is_some() => None,
        Some(Reach::Local(_)) => Some(HistoryPlace::new(true, cfg)),
        Some(Reach::Dial(_)) if host.is_some() => Some(HistoryPlace::new(false, cfg)),
        _ => None,
    };
    let mut bridge = Bridge::new(Box::new(session));
    bridge.door = door;
    bridge.guest_of = of.map(str::to_owned);
    bridge.history_place = history_place;
    bridge.reach = reach;
    bridge.waker = Some(waker);
    if !said.is_empty() {
        // The nesting warning (spec 8.3), shown in the status line.
        bridge.early(Update::Notify {
            title: "warning".into(),
            body: said,
        });
    }
    Ok(Box::new(bridge))
}

/// Why a tmux server of this host is not attached directly (spec 11.1,
/// 11.3): the session daemon adopts it, and its session is attached.
pub(crate) fn local_tmux_refusal() -> String {
    format!(
        "tmux on this host is attached through the session daemon: run `{0} tmux adopt -t NAME`, \
         then `{0} attach -t tmux:NAME`; `-H HOST` attaches a remote tmux server",
        crabitty_brand::BINARY_NAME
    )
}

/// `tmux attach -H HOST [-t SESSION]`: the remote tmux server in control
/// mode over SSH (spec 11.1), as a session link
/// (`session_client::tmux::TmuxLink`) behind the client's link seam. A
/// tmux server of this host is refused ([`local_tmux_refusal`]).
fn attach_tmux(
    host: Option<&str>,
    session: Option<&str>,
    cfg: &crabitty_config::Config,
    broker: &crabitty_tui::app::prompt::PromptBroker,
    waker: Arc<dyn Waker>,
) -> Result<Box<dyn ClientLink>, (u8, String)> {
    let Some(alias) = host else {
        return Err((exit_code::USAGE, local_tmux_refusal()));
    };
    crabitty_session_transport::validate_alias(alias)
        .map_err(|e| (exit_code::USAGE, format!("not an SSH alias: {e:?}")))?;
    let askpass = ssh_askpass(broker);
    let (env, tool) = match &askpass {
        Some(a) => (Some(a.env.clone()), a.tool.clone()),
        None => (None, std::path::PathBuf::new()),
    };
    let target = crabitty_session_transport::SshTarget {
        alias: alias.to_owned(),
        remote_command: None,
        askpass: env,
        tool,
        extra: Vec::new(),
        connect_timeout: None,
    };
    let read_only = cfg.session.host.get(alias).is_some_and(|h| h.read_only);
    let (cols, rows) = term::size().unwrap_or((80, 24));
    let mut options = crabitty_session_client::tmux::TmuxLinkOptions {
        role: if read_only {
            Role::ReadOnly
        } else {
            Role::ReadWrite
        },
        view: ViewMode::Follow,
        waker,
        ..Default::default()
    };
    // The status line takes a row (as for a daemon session).
    let mut size = options.engine.size;
    size.cols = cols.max(1);
    size.rows = rows.saturating_sub(1).max(1);
    options.engine = crabitty_core::apply::engine_config(cfg, size);
    let link = crabitty_session_client::tmux::attach_tmux_with(&target, session, options)
        .map_err(|m| (exit_code::FAILURE, m))?;
    let mut bridge = Bridge::new(link);
    // The askpass endpoint lives as long as the link (`ssh` may ask again
    // while it authenticates).
    bridge.keep = askpass.map(|a| Box::new(a) as Box<dyn std::any::Any + Send>);
    Ok(Box::new(bridge))
}

// ---------------------------------------------------------------- adapter

/// An attached session as the client's link.
struct Bridge {
    link: Box<dyn SessionLink>,
    /// Updates of this process to show before the link's first ones.
    early: Arc<Mutex<Vec<Update>>>,
    /// Kept alive with the link (a tmux link's askpass endpoint).
    keep: Option<Box<dyn std::any::Any + Send>>,
    /// The way to show this session in a window instead; `None` where
    /// such a window could not appear in front of the user.
    door: Option<Door>,
    /// `attach --of OWNER`: the other account whose session this is.
    guest_of: Option<String>,
    /// How to reach the same daemon on a connection of the client's own;
    /// `None` for another account's session and a tmux server.
    reach: Option<Reach>,
    /// Wakes the client's loop when a thread of this bridge has an answer.
    waker: Option<Arc<dyn Waker>>,
    /// Bring-here sources resolved on a thread, for the client's thread to
    /// send (the attachment is used from that thread only).
    resolved: Arc<Mutex<Vec<Resolved>>>,
    /// What each move call of this attachment was for, by its number.
    calls: Mutex<std::collections::HashMap<u32, MoveCall>>,
    /// Where the History screen reads; `None` where the audit log is not
    /// this attachment's to read (another account's session, a paired
    /// device, a tmux server).
    history_place: Option<HistoryPlace>,
    /// The History screen's `audit` channels over this attachment.
    hub: Arc<Hub>,
}

/// How the client reaches the daemon of its session again, on a
/// management connection of its own: the attachment carries no tree and
/// no session list, and ends no other session.
#[derive(Clone)]
enum Reach {
    /// This machine's daemon at this endpoint (never started by this).
    Local(crabitty_session_transport::Endpoint),
    /// The dialer of the attachment: SSH (its askpass prompts go to the
    /// client), or a paired device.
    Dial(Arc<dyn crabitty_session_client::Dialer>),
}

impl Reach {
    fn open(&self) -> Result<crabitty_session_client::Connection, ClientError> {
        use crabitty_session_client::{Connection, HelloOptions, Timing};
        let hello = HelloOptions {
            client_kind: ClientKind::Ctl,
            features: crabitty_session_proto::features::OFFERED,
            max_frame: crabitty_session_proto::DEFAULT_MAX_FRAME,
            app_version: crabitty_brand::VERSION_TEXT.into(),
            resume: false,
        };
        match self {
            Self::Local(e) => {
                let t = crabitty_session_transport::connect_local(
                    e,
                    crabitty_session_transport::Autostart::Never,
                )
                .map_err(ClientError::Transport)?;
                Connection::open(t, hello)
            }
            Self::Dial(d) => Connection::dial(d.clone(), hello, Timing::default()),
        }
    }
}

/// A bring-here source as a thread resolved it against the daemon's tree,
/// or a move to another session whose name a thread resolved.
struct Resolved {
    what: Result<MoveWhat, String>,
    confirmed: bool,
    /// The session it goes into (`move_to`); `None`: this one (bring here).
    into: Option<ids::SessionId>,
    /// A move to another session: answered as [`Update::MovedTo`].
    away: bool,
}

/// What a move call of the attachment asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MoveCall {
    Bring,
    Pane,
    Away,
}

/// The pane or tab to move went away before the move was sent.
const MOVE_GONE: &str = "The pane or tab to move has closed.";

/// Why another account's session cannot move tabs and panes.
const GUEST_MOVES: &str = "Tabs and panes do not move to or from another account's session.";

/// Why a tmux session cannot move tabs and panes.
const TMUX_MOVES: &str = "A tmux session cannot take tabs or panes from other sessions, nor give \
                          them away.";

/// Why a tab could not leave as a session of its own.
const NO_TAB_BREAK: &str = "This tab cannot leave as a session of its own: the session daemon \
                            is older, or this client is attached read-only.";

/// Why the link is not connected for a call.
const NOT_CONNECTED: &str = "The connection to the session daemon is being restored. Try again \
                             in a moment.";

/// What the client's link says for a refused call.
fn refused(r: CallRefused) -> String {
    match r {
        CallRefused::Unsupported => move_in_older(),
        CallRefused::NotConnected => NOT_CONNECTED.to_owned(),
    }
}

/// The client's answer for a move's outcome (texts already cleaned by the
/// link).
fn move_answer(o: MoveOutcome) -> MoveAnswer {
    match o {
        MoveOutcome::Done { name, .. } => MoveAnswer::Done { name },
        MoveOutcome::NeedsConfirm(t) => MoveAnswer::NeedsConfirm(t),
        MoveOutcome::Refused { text, .. } => MoveAnswer::Refused(text),
    }
}

/// The part of `sessions` that `source` names, as `move-tab` and
/// `move-pane` resolve theirs: a tab or pane id alone in whichever session
/// has it, a written session by its name (`NAME`, `=NAME`, `$ID`), else
/// this client's own session `own` (`:N`). What is in `own` already is
/// refused: it is here.
fn resolve_bring(
    sessions: &[TreeSession],
    source: &MoveSource,
    own: &str,
) -> Result<MoveWhat, String> {
    use crabitty_core::launch::control::{PaneSel, TabSel};
    let shown = |n: &str| crabitty_session_proto::text::sanitize(n, 64);
    let t = source.target();
    let has_tab = |s: &TreeSession, id: u64| s.tabs.iter().any(|x| x.tab.0 == id);
    let has_pane = |s: &TreeSession, id: u64| {
        s.tabs
            .iter()
            .flat_map(|x| x.panes.iter())
            .chain(s.parked.iter())
            .any(|p| p.pane.0 == id)
    };
    let session = match (&t.session, t.tab, t.pane) {
        (None, Some(TabSel::Id(id)), _) => sessions
            .iter()
            .find(|s| has_tab(s, id))
            .ok_or_else(|| format!("There is no tab @{id}."))?,
        (None, None, Some(PaneSel::Id(id))) => sessions
            .iter()
            .find(|s| has_pane(s, id))
            .ok_or_else(|| format!("There is no pane %{id}."))?,
        (Some(name), _, _) => {
            let infos: Vec<SessionInfo> = sessions.iter().map(|s| s.info.clone()).collect();
            let id = crabitty_core::launch::resolve_target(Some(name), &infos, false)
                .map_err(|e| crabitty_session_proto::text::sanitize(&e.to_string(), 200))?;
            sessions
                .iter()
                .find(|s| s.info.id == id)
                .ok_or_else(|| format!("There is no session {}.", shown(name)))?
        }
        (None, _, _) => sessions
            .iter()
            .find(|s| s.info.name == own)
            .ok_or_else(|| "This session is not in the daemon's list.".to_owned())?,
    };
    let here = session.info.name == own;
    let name = shown(&session.info.name);
    let pick_tab = |sel: Option<TabSel>| {
        let found = match sel {
            None => session.tabs.iter().find(|x| x.active),
            Some(TabSel::Position(n)) => usize::try_from(n)
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|i| session.tabs.get(i)),
            Some(TabSel::Id(id)) => session.tabs.iter().find(|x| x.tab.0 == id),
        };
        found.ok_or_else(|| match sel {
            Some(TabSel::Position(n)) => format!("Session {name} has no tab {n}."),
            Some(TabSel::Id(id)) => format!("Session {name} has no tab @{id}."),
            None => format!("Session {name} has no active tab."),
        })
    };
    match source {
        MoveSource::Session(_) => {
            if here {
                return Err("That is this session.".into());
            }
            Ok(MoveWhat::Session(session.info.id))
        }
        MoveSource::Tab(_) => {
            let tab = pick_tab(t.tab)?;
            if here {
                return Err("That tab is in this session already.".into());
            }
            Ok(MoveWhat::Tab {
                session: session.info.id,
                tab: tab.tab,
            })
        }
        MoveSource::Pane(_) => {
            let pane = match (t.tab, t.pane) {
                (None, Some(PaneSel::Id(id))) => session
                    .tabs
                    .iter()
                    .flat_map(|x| x.panes.iter())
                    .chain(session.parked.iter())
                    .find(|p| p.pane.0 == id)
                    .map(|p| p.pane)
                    .ok_or_else(|| format!("Session {name} has no pane %{id}."))?,
                (tab, Some(sel)) => {
                    let tab = pick_tab(tab)?;
                    let found = match sel {
                        PaneSel::Position(n) => usize::try_from(n)
                            .ok()
                            .and_then(|n| n.checked_sub(1))
                            .and_then(|i| tab.panes.get(i)),
                        PaneSel::Id(id) => tab.panes.iter().find(|p| p.pane.0 == id),
                    };
                    found
                        .map(|p| p.pane)
                        .ok_or_else(|| format!("That tab of session {name} has no such pane."))?
                }
                (_, None) => return Err(crabitty_core::launch::control::MOVE_FORMS.to_owned()),
            };
            if here {
                return Err("That pane is in this session already.".into());
            }
            Ok(MoveWhat::Pane {
                session: session.info.id,
                pane,
                beside: None,
                axis: None,
            })
        }
    }
}

/// How the client asks the running window instance to show its session
/// in a window: only for a session of this machine's own session service
/// that was attached directly (not over SSH, not on a paired device, not
/// a tmux server). The instance decides whether the client runs in one of
/// its windows.
struct Door {
    gui: Arc<dyn crate::ctl::gui::Gui + Send + Sync>,
    read_only: bool,
    independent: bool,
    waker: Arc<dyn Waker>,
}

impl Bridge {
    fn new(link: Box<dyn SessionLink>) -> Self {
        Self {
            link,
            early: Arc::new(Mutex::new(Vec::new())),
            keep: None,
            door: None,
            guest_of: None,
            reach: None,
            waker: None,
            resolved: Arc::new(Mutex::new(Vec::new())),
            calls: Mutex::new(std::collections::HashMap::new()),
            history_place: None,
            hub: Arc::new(Hub::default()),
        }
    }

    /// Why this attachment cannot move tabs and panes, if it cannot; the
    /// daemon decides the rest.
    fn moves_refused(&self) -> Option<String> {
        if self.guest_of.is_some() {
            return Some(GUEST_MOVES.to_owned());
        }
        if self.link.info().tmux {
            return Some(TMUX_MOVES.to_owned());
        }
        if self.link.features() & crabitty_session_proto::features::MOVE_IN == 0 {
            return Some(move_in_older());
        }
        None
    }

    /// Runs `work` on a thread of its own with a management connection to
    /// the daemon, and hands its update to the client's loop. `Err`:
    /// nothing was asked.
    fn on_daemon(
        &self,
        what: &str,
        unreachable: &str,
        work: impl FnOnce(Result<crabitty_session_client::Connection, String>) -> Update
        + Send
        + 'static,
    ) -> Result<(), String> {
        let (Some(reach), Some(waker)) = (self.reach.clone(), self.waker.clone()) else {
            return Err(unreachable.to_owned());
        };
        let out = self.early.clone();
        std::thread::Builder::new()
            .name(what.to_owned())
            .spawn(move || {
                let conn = reach.open().map_err(|e| message_for(&e));
                let update = work(conn);
                out.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(update);
                waker.wake();
            })
            .map(|_| ())
            .map_err(|e| format!("The request could not be started: {e}."))
    }

    fn early(&self, u: Update) {
        self.early
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(u);
    }

    /// Asks the instance off this thread (it may take its whole answer
    /// time) and hands the update to the client's loop. `false`: nothing
    /// was asked.
    fn ask_door(&self, what: &str, ask: impl FnOnce(&Door) -> Update + Send + 'static) -> bool {
        let Some(door) = &self.door else {
            return false;
        };
        let door = Door {
            gui: door.gui.clone(),
            read_only: door.read_only,
            independent: door.independent,
            waker: door.waker.clone(),
        };
        let out = self.early.clone();
        let spawned = std::thread::Builder::new()
            .name(what.to_owned())
            .spawn(move || {
                let update = ask(&door);
                out.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(update);
                door.waker.wake();
            });
        spawned.is_ok()
    }
}

// ------------------------------------------------- the History screen

/// Where the History screen of an attachment reads.
#[derive(Clone)]
struct HistoryPlace {
    /// The client runs on the session daemon's computer as its account:
    /// that computer's windows are read too.
    here: bool,
    /// `[session.host."<alias>"] remote_command` of the person's
    /// configuration, for each marked computer contacted.
    remote_command: crabitty_history::host::RemoteCommand,
}

impl HistoryPlace {
    fn new(here: bool, cfg: &crabitty_config::Config) -> Self {
        let commands: std::collections::BTreeMap<String, String> = cfg
            .session
            .host
            .iter()
            .filter_map(|(a, h)| Some((a.clone(), h.remote_command.clone()?)))
            .collect();
        Self {
            here,
            remote_command: Arc::new(move |alias: &str| commands.get(alias).cloned()),
        }
    }
}

/// One `audit` channel of the History screen as the attachment's thread
/// keeps it.
#[derive(Default)]
struct PipeSlot {
    chan: Option<crabitty_core::session::ChannelId>,
    /// The daemon said it opened.
    open: bool,
    /// How it ended (cause and the daemon's or link's sentence).
    ended: Option<(crabitty_core::session::ChannelCloseCause, String)>,
    inbox: std::collections::VecDeque<Vec<u8>>,
    inbox_bytes: usize,
}

/// Messages held for a channel's reader at most: above this the channel
/// ends as over its limit (the reading side asks for a few pages at a
/// time, each far smaller).
const MAX_INBOX_BYTES: usize = 32 << 20;

#[derive(Default)]
struct HubState {
    next: u64,
    /// Channels waiting to be opened on the attachment's thread.
    opening: Vec<u64>,
    slots: std::collections::HashMap<u64, PipeSlot>,
    by_chan: std::collections::HashMap<u32, u64>,
    /// Messages to send, in order.
    outbox: Vec<(u64, Vec<u8>)>,
    /// Channels let go: closed on the attachment's thread.
    closing: Vec<u64>,
}

/// The History screen's `audit` channels over the client's own
/// attachment: the attachment is used from the client's thread only, so
/// channels are opened, fed and closed there ([`Hub::pump`],
/// [`Hub::on_update`]); the reading's threads wait here for what comes
/// back. No connection of its own is made, so nothing can ask for a
/// password again.
#[derive(Default)]
struct Hub {
    st: Mutex<HubState>,
    cv: std::sync::Condvar,
    waker: Mutex<Option<SharedWaker>>,
}

/// The client loop's waker, as threads hold it.
type SharedWaker = Arc<dyn Waker>;

fn hub_lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The session client's error for a channel that ended (`opened`: after
/// the daemon accepted it), worded as the history crate reads kinds from
/// it (`host::open_kind`, `host::close_cause`).
fn channel_error(
    cause: crabitty_core::session::ChannelCloseCause,
    reason: &str,
    opened: bool,
) -> ClientError {
    use crabitty_core::session::ChannelCloseCause as C;
    if !opened {
        return ClientError::Daemon {
            code: crabitty_session_proto::msg::ErrorCode::Forbidden,
            message: reason.to_owned(),
        };
    }
    let why = match cause {
        // The connection is gone: no "closed" sentence of the daemon's.
        C::LinkEnded => {
            return ClientError::Transport(crabitty_session_transport::TransportError::Io(
                std::io::Error::new(
                    std::io::ErrorKind::ConnectionAborted,
                    "the connection to the session daemon was lost",
                ),
            ));
        }
        C::PluginGone => "the plugin stopped",
        C::Limit => "a channel limit was exceeded",
        C::Detached => "detached",
        C::Normal | C::Refused | C::Error => "closed",
    };
    ClientError::Transport(crabitty_session_transport::TransportError::Io(
        std::io::Error::new(
            std::io::ErrorKind::ConnectionAborted,
            format!("{}{why}", crabitty_history::host::CLOSED_PREFIX),
        ),
    ))
}

impl Hub {
    fn wake(&self) {
        if let Some(w) = hub_lock(&self.waker).as_ref() {
            w.wake();
        }
    }

    /// Opens an `audit` channel on the attachment (from a reading's
    /// thread), waiting at most `within` for the daemon's answer.
    fn open(
        self: &Arc<Self>,
        within: std::time::Duration,
    ) -> Result<Box<dyn crabitty_history::host::Pipe>, ClientError> {
        let token = {
            let mut st = hub_lock(&self.st);
            st.next += 1;
            let t = st.next;
            st.slots.insert(t, PipeSlot::default());
            st.opening.push(t);
            t
        };
        self.wake();
        let until = std::time::Instant::now() + within;
        let mut st = hub_lock(&self.st);
        loop {
            let Some(slot) = st.slots.get(&token) else {
                return Err(ClientError::Timeout);
            };
            if slot.open {
                drop(st);
                return Ok(Box::new(HubPipe {
                    hub: self.clone(),
                    token,
                }));
            }
            if let Some((cause, reason)) = slot.ended.clone() {
                st.slots.remove(&token);
                return Err(channel_error(cause, &reason, false));
            }
            let now = std::time::Instant::now();
            if now >= until {
                // Closed when its open is answered after all.
                st.closing.push(token);
                drop(st);
                self.wake();
                return Err(ClientError::Timeout);
            }
            st = self
                .cv
                .wait_timeout(st, until - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }

    /// On the attachment's thread: opens what waits to be opened, sends
    /// what waits to be sent, closes what was let go.
    fn pump(&self, link: &dyn SessionLink) {
        let mut st = hub_lock(&self.st);
        if st.opening.is_empty() && st.outbox.is_empty() && st.closing.is_empty() {
            return;
        }
        for token in std::mem::take(&mut st.opening) {
            match link.open_channel(
                crabitty_plugin_audit_log::remote::PLUGIN_ID,
                crabitty_plugin_audit_log::proto::CHANNEL,
            ) {
                Ok(c) => {
                    st.by_chan.insert(c.0, token);
                    if let Some(s) = st.slots.get_mut(&token) {
                        s.chan = Some(c);
                    }
                }
                Err(why) => {
                    if let Some(s) = st.slots.get_mut(&token) {
                        s.ended = Some((
                            crabitty_core::session::ChannelCloseCause::Refused,
                            crabitty_session_proto::text::sanitize(&why, 256),
                        ));
                    }
                }
            }
        }
        for (token, bytes) in std::mem::take(&mut st.outbox) {
            if let Some(c) = st
                .slots
                .get(&token)
                .filter(|s| s.open && s.ended.is_none())
                .and_then(|s| s.chan)
            {
                link.channel_send(c, bytes);
            }
        }
        for token in std::mem::take(&mut st.closing) {
            // A channel the daemon closed has no `chan` any more.
            if let Some(s) = st.slots.remove(&token)
                && let Some(c) = s.chan
            {
                st.by_chan.remove(&c.0);
                link.close_channel(c);
            }
        }
        drop(st);
        self.cv.notify_all();
    }

    /// A channel update of the attachment, when it is one of these
    /// channels (`true`: taken).
    fn on_update(&self, u: &SessionUpdate) -> bool {
        let mut guard = hub_lock(&self.st);
        let st = &mut *guard;
        let chan = match u {
            SessionUpdate::ChannelOpened(c)
            | SessionUpdate::ChannelData { chan: c, .. }
            | SessionUpdate::ChannelClosed { chan: c, .. } => *c,
            _ => return false,
        };
        let Some(token) = st.by_chan.get(&chan.0).copied() else {
            return false;
        };
        let Some(slot) = st.slots.get_mut(&token) else {
            return true;
        };
        match u {
            SessionUpdate::ChannelOpened(_) => slot.open = true,
            SessionUpdate::ChannelData { bytes, .. } => {
                if slot.inbox_bytes.saturating_add(bytes.len()) > MAX_INBOX_BYTES {
                    slot.ended = Some((
                        crabitty_core::session::ChannelCloseCause::Limit,
                        "too much waits to be read".to_owned(),
                    ));
                    st.closing.push(token);
                } else {
                    slot.inbox_bytes += bytes.len();
                    slot.inbox.push_back(bytes.clone());
                }
            }
            SessionUpdate::ChannelClosed { cause, reason, .. } => {
                slot.ended = Some((*cause, reason.clone()));
                slot.chan = None;
                st.by_chan.remove(&chan.0);
            }
            _ => {}
        }
        drop(guard);
        self.cv.notify_all();
        true
    }
}

/// One `audit` channel as a reading's thread uses it.
struct HubPipe {
    hub: Arc<Hub>,
    token: u64,
}

impl crabitty_history::host::Pipe for HubPipe {
    fn send(&mut self, data: &[u8]) -> Result<(), ClientError> {
        {
            let mut st = hub_lock(&self.hub.st);
            let Some(slot) = st.slots.get(&self.token) else {
                return Err(channel_error(
                    crabitty_core::session::ChannelCloseCause::LinkEnded,
                    "",
                    true,
                ));
            };
            if let Some((cause, reason)) = &slot.ended {
                return Err(channel_error(*cause, reason, true));
            }
            st.outbox.push((self.token, data.to_vec()));
        }
        self.hub.wake();
        Ok(())
    }

    fn recv(&mut self, timeout: std::time::Duration) -> Result<Option<Vec<u8>>, ClientError> {
        let until = std::time::Instant::now() + timeout;
        let mut st = hub_lock(&self.hub.st);
        loop {
            let Some(slot) = st.slots.get_mut(&self.token) else {
                return Err(channel_error(
                    crabitty_core::session::ChannelCloseCause::LinkEnded,
                    "",
                    true,
                ));
            };
            if let Some(b) = slot.inbox.pop_front() {
                slot.inbox_bytes = slot.inbox_bytes.saturating_sub(b.len());
                return Ok(Some(b));
            }
            if let Some((cause, reason)) = &slot.ended {
                return Err(channel_error(*cause, reason, true));
            }
            let now = std::time::Instant::now();
            if now >= until {
                return Ok(None);
            }
            st = self
                .hub
                .cv
                .wait_timeout(st, until - now)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
        }
    }
}

impl Drop for HubPipe {
    fn drop(&mut self) {
        hub_lock(&self.hub.st).closing.push(self.token);
        self.hub.wake();
    }
}

/// What the History screen sends its reading.
enum ToReader {
    Ask {
        id: u64,
        request: crabitty_core::views::ViewRequest,
        prepare: Option<crabitty_core::views::nav::Preparer>,
    },
    Flip(crabitty_tui::app::history::Switch),
}

/// The History screen's reading as the client holds it: questions go to
/// the reading's thread, answers come back here. Dropping it ends the
/// reading (its thread commits new key pins and stops).
struct ClientReader {
    tx: std::sync::mpsc::Sender<ToReader>,
    news: NewsBox,
}

/// What the reading's thread says to the screen, waiting to be taken.
type NewsBox = Arc<Mutex<Vec<crabitty_tui::app::history::HistoryNews>>>;

impl crabitty_tui::app::history::HistoryReader for ClientReader {
    fn ask(
        &self,
        id: u64,
        request: crabitty_core::views::ViewRequest,
        prepare: Option<crabitty_core::views::nav::Preparer>,
    ) {
        let _ = self.tx.send(ToReader::Ask {
            id,
            request,
            prepare,
        });
    }

    fn flip(&self, which: crabitty_tui::app::history::Switch) {
        let _ = self.tx.send(ToReader::Flip(which));
    }

    fn take(&self) -> Vec<crabitty_tui::app::history::HistoryNews> {
        std::mem::take(&mut *hub_lock(&self.news))
    }
}

mod reading {
    //! The History screen's reading on a thread of its own: the audit
    //! log's history view (`History`, the window's History tab's own code)
    //! driven over the reading side of the history crate, its answers in
    //! the core's view types.

    use std::path::{Path, PathBuf};
    use std::sync::mpsc::{Receiver, TryRecvError};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use crabitty_core::Waker;
    use crabitty_core::views::nav::Preparer;
    use crabitty_core::views::{self as cv, ViewAnswer, ViewRequest};
    use crabitty_history::convert;
    use crabitty_history::host::ClientHost;
    use crabitty_history::sources::{Reading, ReadingOptions};
    use crabitty_plugin_audit_log::clock::LocalTime;
    use crabitty_plugin_audit_log::directory;
    use crabitty_plugin_audit_log::history::{self, Act, Ctx, History, Waits, action};
    use crabitty_plugin_audit_log::query::OutEvent;
    use crabitty_plugin_audit_log::remote::QueryApi;
    use crabitty_plugin_audit_log::service::Host;
    use crabitty_plugin_rpc::api::WitError;
    use crabitty_plugin_rpc::hosts as rh;
    use crabitty_plugin_rpc::value::{Bytes, Value};
    use crabitty_plugin_rpc::views as rv;
    use crabitty_tui::app::history::{
        ACCEPT_IN_WINDOW, HistoryNews, HistorySources, NO_ADDING, Switch, sign_in_elsewhere,
    };

    use super::{ToReader, hub_lock};

    /// How long one question may wait for this computer's own log (its
    /// reader is a thread of this process), as the window's tab waits.
    const SETTLE: Duration = Duration::from_millis(150);
    /// The longest wait for channel events before questions are read.
    const STEP: Duration = Duration::from_millis(25);
    /// "Ask again" is sent at most this often while answers stream in.
    const NEWS_EVERY: Duration = Duration::from_millis(120);
    /// What the reading side says of this computer's windows' log when it
    /// has none to read (the audit library's words; matched, not shown).
    const WINDOW_LOG_NOT_OPEN: &str = "The log is not open yet.";

    /// The reading side's host calls, with the SSH Manager's published
    /// list read from this computer's data folder (`shares.read`, which a
    /// plugin host answers in a window).
    pub(super) struct Side<'a> {
        pub(super) host: &'a mut ClientHost,
        pub(super) data_root: Option<&'a Path>,
    }

    /// The published list's bytes: never through a link, at most
    /// [`directory::MAX_BYTES`] (the list is parsed and cleaned by the
    /// reading side as hostile input).
    fn share_bytes(p: &Path) -> Result<Vec<u8>, WitError> {
        use std::io::Read;
        match std::fs::symlink_metadata(p) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(WitError::Gone),
            Err(e) => return Err(WitError::Other(e.kind().to_string())),
            Ok(m) if !m.file_type().is_file() => {
                return Err(WitError::Other("not a file".into()));
            }
            Ok(_) => {}
        }
        let f = std::fs::File::open(p).map_err(|e| WitError::Other(e.kind().to_string()))?;
        let mut buf = Vec::new();
        f.take(directory::MAX_BYTES as u64 + 1)
            .read_to_end(&mut buf)
            .map_err(|e| WitError::Other(e.kind().to_string()))?;
        Ok(buf)
    }

    impl Host for Side<'_> {
        fn call(&mut self, name: &str, args: &[u8]) -> Result<Vec<u8>, String> {
            if name == rh::names::SHARES_READ {
                let (plugin, share) =
                    <(String, String)>::from_bytes(args).map_err(|e| format!("{name}: {e}"))?;
                let r: rh::SharesReadResult = match self.data_root {
                    Some(root) if plugin == directory::SSH_MANAGER && share == directory::SHARE => {
                        share_bytes(&directory::path(root)).map(Bytes)
                    }
                    _ => Err(WitError::Denied("shares".into())),
                };
                return Ok(r.to_bytes());
            }
            self.host.call(name, args)
        }
    }

    /// A start of the plugin's view as the core's.
    fn start_of(s: rv::ViewStart) -> cv::ViewStart {
        match s {
            rv::ViewStart::Search(q) => cv::ViewStart::Search(q),
            rv::ViewStart::Timeline(source, block) => cv::ViewStart::Timeline(source, block),
        }
    }

    /// The computer a block of the page of what is searched names.
    fn alias_of_block(block: &str) -> &str {
        block.strip_prefix(history::line::HOST).unwrap_or(block)
    }

    /// Details as this client offers them: signing in to a computer and
    /// accepting a changed audit key are a window's (a field says so
    /// instead of the action), and a computer is not added by name.
    fn client_details(mut d: cv::BlockDetails, block: &str) -> cv::BlockDetails {
        let mut said: Vec<(String, String)> = Vec::new();
        d.actions.retain(|(id, _)| match id.as_str() {
            action::SIGN_IN => {
                said.push((
                    "Sign in".to_owned(),
                    sign_in_elsewhere(alias_of_block(block)),
                ));
                false
            }
            action::ACCEPT => {
                said.push(("Note".to_owned(), ACCEPT_IN_WINDOW.to_owned()));
                false
            }
            action::ADD => {
                said.push(("Note".to_owned(), NO_ADDING.to_owned()));
                false
            }
            _ => true,
        });
        for (label, text) in said {
            if !d.fields.iter().any(|(l, _)| *l == label) {
                d.fields.push((label, cv::FieldValue::Text(text)));
            }
        }
        d
    }

    struct Worker {
        reading: Reading,
        history: History,
        data_root: Option<PathBuf>,
        local: LocalTime,
        sources: HistorySources,
        /// Answers came since "ask again" was last sent.
        dirty: bool,
        last_news: Option<Instant>,
    }

    fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }

    impl Worker {
        /// Answers through `f`, waiting up to [`SETTLE`] while it waits for
        /// this computer's own log.
        fn settle<T>(
            &mut self,
            mut f: impl FnMut(&mut History, &mut QueryApi, &mut Side<'_>, &Ctx<'_>) -> (T, Waits),
        ) -> T {
            let until = Instant::now() + SETTLE;
            loop {
                let running = |_: &str, _: u64, _: u64| -> Option<Vec<OutEvent>> { None };
                let ctx = Ctx {
                    now_ms: now_ms(),
                    local: &self.local,
                    running: &running,
                };
                let (api, host) = self.reading.parts();
                let mut side = Side {
                    host,
                    data_root: self.data_root.as_deref(),
                };
                let (v, waits) = f(&mut self.history, api, &mut side, &ctx);
                if !waits.local || Instant::now() >= until {
                    return v;
                }
                if self.reading.pump(Duration::from_millis(5)) {
                    self.dirty = true;
                }
            }
        }

        /// The switches as the screen shows them.
        fn switches(&mut self) -> HistoryNews {
            let (_, host) = self.reading.parts();
            let mut side = Side {
                host,
                data_root: self.data_root.as_deref(),
            };
            let s = self.history.tab_mut(&mut side).switches;
            HistoryNews::Switches {
                local: s.local,
                remote: s.remote,
            }
        }

        /// The logs read, named, with the marked computers as listed now.
        fn sources(&mut self) -> Option<HistoryNews> {
            let (api, _) = self.reading.parts();
            let marked = api.directory().marked().count();
            if marked == self.sources.marked {
                return None;
            }
            self.sources.marked = marked;
            Some(HistoryNews::Sources(self.sources.clone()))
        }

        fn flip(&mut self, which: Switch, out: &mut Vec<HistoryNews>) {
            {
                let (_, host) = self.reading.parts();
                let mut side = Side {
                    host,
                    data_root: self.data_root.as_deref(),
                };
                let s = &mut self.history.tab_mut(&mut side).switches;
                match which {
                    Switch::Local => s.local = !s.local,
                    Switch::Remote => s.remote = !s.remote,
                }
            }
            out.push(self.switches());
            out.push(HistoryNews::Invalidate(None));
        }

        fn ask(
            &mut self,
            id: u64,
            request: ViewRequest,
            prepare: Option<Preparer>,
            out: &mut Vec<HistoryNews>,
        ) {
            let mut open = None;
            let answer = match request {
                ViewRequest::Search { query, next, max } => {
                    let r = self.settle(|h, api, side, ctx| {
                        h.search(api, side, &query, next.as_deref(), max, ctx)
                    });
                    let windows = self.reading.has_window_log();
                    // Which hit a first page selects, as the window asks it
                    // (`views2-guest.selected-at-first`): its first result.
                    let selected = if next.is_none() {
                        self.history.selected_at_first(&query)
                    } else {
                        None
                    };
                    ViewAnswer::Hits(r.map(|hits| {
                        let mut hits = convert::hits(hits);
                        let named = selected.and_then(|i| hits.hits.get(i as usize)).cloned();
                        // A result that has not come yet (the place after
                        // the page's last hit) stays named as that place.
                        let to_come = selected.is_some_and(|i| i as usize >= hits.hits.len());
                        // A computer is read here when it is marked, or for
                        // one search with on:NAME; not added by name.
                        hits.hits.retain(|h| h.source != history::ADD_HOST);
                        hits.selected = match named {
                            Some(n) => hits.hits.iter().position(|h| *h == n),
                            None if to_come => Some(hits.hits.len()),
                            None => None,
                        };
                        // Without a windows' log of this computer to read,
                        // its absence is said by the screen's own line.
                        if !windows {
                            hits.note = hits
                                .note
                                .map(|n| {
                                    n.replace(WINDOW_LOG_NOT_OPEN, "")
                                        .split_whitespace()
                                        .collect::<Vec<_>>()
                                        .join(" ")
                                })
                                .filter(|n| !n.is_empty());
                        }
                        hits
                    }))
                }
                ViewRequest::Timeline {
                    source,
                    anchor,
                    direction,
                    max,
                } => {
                    let d = convert::direction(direction);
                    let r = self.settle(|h, api, side, ctx| {
                        h.timeline(api, side, &source, anchor.as_deref(), d, max, ctx)
                    });
                    ViewAnswer::Page(r.map(convert::page))
                }
                ViewRequest::Details { source, block } => {
                    let r = self.settle(|h, api, side, _| h.details(api, side, &source, &block));
                    ViewAnswer::Details(r.map(|d| client_details(convert::details(d), &block)))
                }
                ViewRequest::Action {
                    source,
                    block,
                    action: act,
                } => {
                    let r = match act.as_str() {
                        action::SIGN_IN => Err(sign_in_elsewhere(alias_of_block(&block))),
                        action::ACCEPT => Err(ACCEPT_IN_WINDOW.to_owned()),
                        action::ADD => Err(NO_ADDING.to_owned()),
                        _ => {
                            let done = self.settle(|h, api, side, _| {
                                (h.action(api, side, &source, &block, &act), Waits::default())
                            });
                            match done {
                                Ok(Act::Open(start)) => {
                                    open = Some(start_of(start));
                                    Ok(())
                                }
                                Ok(Act::Remove(alias)) => {
                                    let (api, host) = self.reading.parts();
                                    api.remove_host(host, &alias);
                                    open = Some(cv::ViewStart::Search(String::new()));
                                    Ok(())
                                }
                                Ok(Act::Accept(_)) => Err(ACCEPT_IN_WINDOW.to_owned()),
                                Ok(Act::AddForm) => Err(NO_ADDING.to_owned()),
                                Err(e) => Err(e),
                            }
                        }
                    };
                    ViewAnswer::Done(r)
                }
                ViewRequest::Closed => {
                    self.history.closed();
                    return;
                }
            };
            if let Some(p) = prepare {
                out.push(HistoryNews::Answer {
                    id,
                    answer: Box::new(p.prepare(answer)),
                });
            }
            if let Some(start) = open {
                out.push(HistoryNews::Open(start));
            }
            out.extend(self.sources());
        }

        fn end(mut self) {
            self.history.closed();
            let _ = self.reading.finish();
        }
    }

    /// The reading's thread: opens the reading, answers the screen's
    /// questions, and tells it to ask again when answers came in.
    pub(super) fn run(
        opts: ReadingOptions,
        sources: HistorySources,
        rx: Receiver<ToReader>,
        news: Arc<Mutex<Vec<HistoryNews>>>,
        waker: Arc<dyn Waker>,
    ) {
        let say = |n: Vec<HistoryNews>| {
            if n.is_empty() {
                return;
            }
            hub_lock(&news).extend(n);
            waker.wake();
        };
        let data_root = opts.data_root.clone();
        let reading = match Reading::open(opts) {
            Ok(r) => r,
            Err(e) => {
                say(vec![HistoryNews::Failed(format!(
                    "The history could not be read: {e}"
                ))]);
                return;
            }
        };
        let mut w = Worker {
            reading,
            history: History::default(),
            data_root,
            local: LocalTime::system(),
            sources,
            dirty: false,
            last_news: None,
        };
        let mut first = vec![HistoryNews::Sources(w.sources.clone())];
        first.extend(w.sources());
        first.push(w.switches());
        say(first);
        loop {
            let mut out = Vec::new();
            loop {
                match rx.try_recv() {
                    Ok(ToReader::Ask {
                        id,
                        request,
                        prepare,
                    }) => w.ask(id, request, prepare, &mut out),
                    Ok(ToReader::Flip(which)) => w.flip(which, &mut out),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        w.end();
                        return;
                    }
                }
            }
            if w.reading.pump(STEP) {
                w.dirty = true;
            }
            if w.dirty && w.history.open && w.last_news.is_none_or(|t| t.elapsed() >= NEWS_EVERY) {
                let (api, host) = w.reading.parts();
                let mut side = Side {
                    host,
                    data_root: w.data_root.as_deref(),
                };
                w.history.continue_fetches(api, &mut side);
                out.push(HistoryNews::Invalidate(None));
                w.dirty = false;
                w.last_news = Some(Instant::now());
            }
            say(out);
        }
    }
}

fn wp(p: PaneId) -> ids::PaneId {
    ids::PaneId(p.0)
}

fn wt(t: crabitty_core::layout::TabId) -> ids::TabId {
    ids::TabId(t.0)
}

fn dir(d: crabitty_core::layout::Direction) -> Dir {
    use crabitty_core::layout::Direction as D;
    match d {
        D::Left => Dir::Left,
        D::Right => Dir::Right,
        D::Up => Dir::Up,
        D::Down => Dir::Down,
    }
}

/// The protocol's intent for a client command (this process's ids, which
/// the link maps to wire ids).
fn intent(c: Cmd) -> Intent {
    use crabitty_core::layout::Axis;
    match c {
        Cmd::NewTab => Intent::NewTab(Launch::default()),
        Cmd::CloseTab { tab, confirmed } => Intent::CloseTab {
            tab: wt(tab),
            confirmed,
        },
        Cmd::GotoTab { tab } => Intent::GotoTab { tab: wt(tab) },
        Cmd::MoveTab { tab, index } => Intent::MoveTab {
            tab: wt(tab),
            index,
        },
        Cmd::RenameTab { tab, name } => Intent::RenameTab { tab: wt(tab), name },
        Cmd::DuplicateTab { tab } => Intent::DuplicateTab { tab: wt(tab) },
        Cmd::Split { pane, axis } => Intent::Split {
            pane: wp(pane),
            axis: match axis {
                Axis::Horizontal => WAxis::Horizontal,
                Axis::Vertical => WAxis::Vertical,
            },
            launch: Launch::default(),
        },
        Cmd::ClosePane { pane, confirmed } => Intent::ClosePane {
            pane: wp(pane),
            confirmed,
        },
        Cmd::FocusPane { pane } => Intent::FocusPane { pane: wp(pane) },
        Cmd::FocusDirection { dir: d } => Intent::FocusDirection { dir: dir(d) },
        Cmd::CyclePane { forward } => Intent::CyclePane { forward },
        Cmd::ResizePane { dir: d } => Intent::ResizePane { dir: dir(d) },
        Cmd::DragDivider { tab, path, pos } => Intent::DragDivider {
            tab: wt(tab),
            path,
            pos,
        },
        Cmd::Equalize { tab } => Intent::Equalize { tab: wt(tab) },
        Cmd::ToggleZoom { tab } => Intent::ToggleZoom { tab: wt(tab) },
        Cmd::Park { pane } => Intent::Park {
            pane: wp(pane),
            reason: ParkReason::User,
        },
        Cmd::RestoreParked { pane, how } => Intent::RestoreParked {
            selector: TaskSelector::Pane(wp(pane)),
            how: match how {
                RestoreHow::Replace => WRestoreHow::Replace,
                RestoreHow::Split => WRestoreHow::Split,
                RestoreHow::Tab => WRestoreHow::Tab,
            },
        },
        Cmd::DismissParked { pane } => Intent::DismissParked { pane: wp(pane) },
        Cmd::ToggleTraySeen => Intent::ToggleTraySeen,
        Cmd::Job {
            pane,
            number,
            background,
        } => Intent::Job {
            pane: wp(pane),
            number,
            background,
        },
        Cmd::RenameSession { name } => Intent::RenameSession { name },
        Cmd::SetMonitor {
            pane,
            activity,
            silence_s,
        } => Intent::SetMonitor {
            pane: wp(pane),
            activity,
            silence_s,
        },
        Cmd::PaneToTab { pane } => Intent::PaneToTab { pane: wp(pane) },
        Cmd::JoinPane { pane, tab } => Intent::JoinPane {
            pane: wp(pane),
            tab: wt(tab),
            beside: None,
            axis: None,
        },
        Cmd::SwapPane { pane, dir: d } => Intent::SwapPane {
            pane: wp(pane),
            dir: dir(d),
        },
    }
}

/// The client's update for a link update (`None`: not the client's
/// business: events, plugin channels).
fn update(u: SessionUpdate) -> Option<Update> {
    Some(match u {
        SessionUpdate::Layout(v) => {
            let l = &v.layout;
            let layout = ViewLayout {
                name: v.name.clone(),
                tabs: l
                    .tabs()
                    .iter()
                    .map(|t| ViewTab {
                        id: t.id(),
                        name: t.name().map(str::to_owned),
                        tree: t.tree().clone(),
                        bell: t.bell(),
                        activity: t.activity(),
                    })
                    .collect(),
                active: l.active_index(),
                tray: l
                    .tray()
                    .iter()
                    .map(|c| ViewCard {
                        pane: c.pane(),
                        from_tab: c.from_tab(),
                        parked_ms: c.parked_ms(),
                        started_ms: c.started_ms(),
                        state: c.task_state(),
                        bell: c.bell(),
                        activity: c.activity(),
                        unseen: c.unseen(),
                        title: c.title().to_owned(),
                    })
                    .collect(),
            };
            let facts = v
                .facts
                .iter()
                .map(|(p, f)| {
                    (
                        *p,
                        ViewFacts {
                            program: f.program.clone(),
                            exited: f.exited.as_ref().map(|e| (e.code, e.signal)),
                            monitor_activity: f.monitor_activity,
                            monitor_silence_s: f.monitor_silence_s,
                        },
                    )
                })
                .collect();
            Update::Layout {
                layout,
                facts,
                daemon_now_ms: v.daemon_now_ms,
                received: v.received,
            }
        }
        SessionUpdate::PaneAdded { pane, handle } => Update::PaneAdded {
            pane,
            handle: handle as Box<dyn AppPane>,
        },
        SessionUpdate::PaneGone { pane, .. } => Update::PaneGone { pane },
        SessionUpdate::Size { cols, rows, .. } => Update::Size { cols, rows },
        SessionUpdate::Meta { pane, meta } => Update::Meta {
            pane,
            jobs: meta
                .jobs
                .iter()
                .map(|j| ViewJob {
                    number: j.number,
                    running: j.state == JobStateDoc::Running,
                    stopped: j.state == JobStateDoc::Stopped,
                    command: j.command.clone(),
                })
                .collect(),
        },
        SessionUpdate::TrayPreview { pane, lines } => Update::TrayPreview { pane, lines },
        SessionUpdate::IntentResult { id, outcome } => Update::IntentResult {
            id,
            outcome: match outcome {
                IntentOutcome::Applied { .. } => Outcome::Applied,
                IntentOutcome::NeedsConfirm(t) => Outcome::NeedsConfirm(t),
                IntentOutcome::Stale => Outcome::Stale,
                IntentOutcome::Forbidden => Outcome::Forbidden,
                IntentOutcome::Limited => Outcome::Limited,
                IntentOutcome::Failed(m) => Outcome::Failed(m),
            },
        },
        SessionUpdate::Notify(n) => Update::Notify {
            title: n.title,
            body: n.body,
        },
        SessionUpdate::ClipboardWrite { pane, kind, data } => Update::ClipboardWrite {
            pane,
            primary: kind == ClipboardKind::Primary,
            data,
        },
        SessionUpdate::ClipboardRead { id, pane, .. } => Update::ClipboardRead { id, pane },
        SessionUpdate::Confirm(p) => Update::Confirm {
            id: p.id,
            title: p.title,
            detail: p.detail,
            always: p.always,
        },
        SessionUpdate::Connection(s) => Update::Connection(s),
        SessionUpdate::Ended { code } => Update::Ended(code),
        SessionUpdate::Detached { by_other } => Update::Detached { by_other },
        SessionUpdate::Sessions(list) => Update::Sessions(
            list.into_iter()
                .filter(|s| !s.dormant)
                .map(|s| s.name)
                .collect(),
        ),
        SessionUpdate::Roster(r) => Update::Roster(r),
        SessionUpdate::Controls(l) => Update::Controls(l),
        SessionUpdate::ControlKicked { control, outcome } => {
            Update::ControlKicked { control, outcome }
        }
        // The client asks for a tab to leave only from the close question.
        SessionUpdate::TabBroken { result, .. } => Update::TabDetached(match result {
            Ok(b) => MoveAnswer::Done { name: b.name },
            Err(why) => MoveAnswer::Refused(why),
        }),
        SessionUpdate::Merged { into_name, .. } => Update::Merged { into_name },
        SessionUpdate::HostStats(f) => Update::HostStats(f),
        SessionUpdate::Event(_)
        | SessionUpdate::ChannelOpened(_)
        | SessionUpdate::ChannelData { .. }
        | SessionUpdate::ChannelClosed { .. } => return None,
        // A move's answer is matched to its call by the bridge
        // (`take_updates`); a raise is a window's, and the client never
        // says it can be raised.
        SessionUpdate::MovedIn { .. } | SessionUpdate::RaiseAsked { .. } => return None,
    })
}

impl ClientLink for Bridge {
    fn info(&self) -> SessionInfoView {
        self.link.info()
    }

    fn admin(&self) -> bool {
        self.link.admin()
    }

    fn guest_of(&self) -> Option<String> {
        self.guest_of.clone()
    }

    fn control_kick(&self, control: u64) -> bool {
        self.link.control_kick(control)
    }

    fn send(&self, c: Cmd) -> IntentId {
        self.link.send_intent(intent(c))
    }

    fn take_updates(&self) -> Vec<Update> {
        let mut out = std::mem::take(
            &mut *self
                .early
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        // Bring-here sources resolved since: sent on the attachment from
        // this thread, their call numbers kept before any answer is read.
        let resolved = std::mem::take(
            &mut *self
                .resolved
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for r in resolved {
            let answer = |a| {
                if r.away {
                    Update::MovedTo(a)
                } else {
                    Update::Brought(a)
                }
            };
            match r.what {
                Err(why) => out.push(answer(MoveAnswer::Refused(why))),
                Ok(what) => {
                    let sent = match r.into {
                        Some(into) => self.link.move_to(into, what, true, r.confirmed),
                        None => self.link.move_in(what, true, r.confirmed),
                    };
                    match sent {
                        Ok(call) => {
                            self.calls
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .insert(
                                    call,
                                    if r.away {
                                        MoveCall::Away
                                    } else {
                                        MoveCall::Bring
                                    },
                                );
                        }
                        Err(e) => out.push(answer(MoveAnswer::Refused(refused(e)))),
                    }
                }
            }
        }
        // The History screen's channels: opened, fed and closed on this
        // thread, their messages handed to the reading's threads.
        self.hub.pump(self.link.as_ref());
        for u in self.link.take_updates() {
            if self.hub.on_update(&u) {
                continue;
            }
            if let SessionUpdate::MovedIn { call, outcome } = u {
                let asked = self
                    .calls
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&call);
                let answer = move_answer(outcome);
                match asked {
                    Some(MoveCall::Bring) => out.push(Update::Brought(answer)),
                    Some(MoveCall::Pane) => out.push(Update::PaneDetached(answer)),
                    Some(MoveCall::Away) => out.push(Update::MovedTo(answer)),
                    // Not this client's call.
                    None => {}
                }
                continue;
            }
            out.extend(update(u));
        }
        self.hub.pump(self.link.as_ref());
        out
    }

    fn history(&self) -> Result<Box<dyn crabitty_tui::app::history::HistoryReader>, String> {
        use crabitty_tui::app::history::{HistorySources, NOT_OWNER};
        let refused = || NOT_OWNER.to_owned();
        let place = self.history_place.clone().ok_or_else(refused)?;
        let info = self.link.info();
        if self.guest_of.is_some()
            || !self.link.admin()
            || info.role == crabitty_core::session::Role::ReadOnly
            || info.tmux
        {
            return Err(refused());
        }
        let waker = self.waker.clone().ok_or_else(refused)?;
        *hub_lock(&self.hub.waker) = Some(waker.clone());
        let here =
            crabitty_core::elevation::machine_name().unwrap_or_else(|| "this computer".to_owned());
        let machine = crabitty_session_proto::text::sanitize(&info.host, 64);
        let machine = if machine.is_empty() {
            here.clone()
        } else {
            machine
        };
        let sources = HistorySources {
            sessions_on: machine.clone(),
            windows: place.here,
            here,
            marked: 0,
        };
        let hub = self.hub.clone();
        let open: crabitty_history::host::OpenPipe =
            Arc::new(move |within: std::time::Duration| hub.open(within));
        let dirs = crabitty_config::dirs::AppDirs::from_env();
        let opts = crabitty_history::sources::ReadingOptions {
            data_root: dirs.as_ref().map(|d| d.data.clone()),
            state_dir: dirs.as_ref().map(|d| d.state.clone()),
            service: crabitty_history::sources::Service::Custom {
                open,
                machine: Some(machine),
            },
            // This computer's windows only on the daemon's own computer as
            // its account; their stored output is shown in the
            // play-by-play, so their output key is read (never made).
            window_log: place.here,
            output: place.here,
            remote_command: place.remote_command,
            ..crabitty_history::sources::ReadingOptions::default()
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let news = Arc::new(Mutex::new(Vec::new()));
        let out = news.clone();
        std::thread::Builder::new()
            .name("history-reading".into())
            .spawn(move || reading::run(opts, sources, rx, out, waker))
            .map_err(|e| format!("The history could not be read: {e}"))?;
        Ok(Box::new(ClientReader { tx, news }))
    }

    fn report_area(&self, cols: u16, rows: u16, cell_px: (u16, u16)) {
        self.link.report_area(cols, rows, cell_px);
    }

    fn presence(&self, p: Presence) {
        self.link.presence(p);
    }

    fn want_history(&self, pane: PaneId, view_top_row: u64) {
        self.link.want_history(pane, view_top_row);
    }

    fn list_sessions(&self) {
        self.link.list_sessions();
    }

    fn window_offer(&self) {
        // Without an answer the client does not offer the key.
        self.ask_door("window-offer", |door| {
            Update::WindowOffer(door.gui.inside())
        });
    }

    fn open_window(&self) {
        // The name the session has now: it may have been renamed since
        // the attach.
        let name = self.link.info().name;
        let asked = self.ask_door("window-open", move |door| {
            Update::WindowOpened(crate::ctl::gui::open_as_window(
                &*door.gui,
                &name,
                door.read_only,
                door.independent,
            ))
        });
        if !asked {
            // The client waits for an answer: it stays attached.
            self.early(Update::WindowOpened(Err(
                "this session cannot be opened as a window from here".into(),
            )));
        }
    }

    fn independent_focus(&self, tab: crabitty_core::layout::TabId, pane: PaneId) {
        self.link.independent_focus(tab, pane);
    }

    fn answer(&self, a: Answer) {
        self.link.answer(match a {
            Answer::Clipboard { id, data } => ClientAnswer::Clipboard { id, data },
            Answer::Confirm { id, choice } => ClientAnswer::Confirm {
                id,
                choice: match choice {
                    Choice::Accept => ConfirmChoice::Accept,
                    Choice::AcceptAlways => ConfirmChoice::AcceptAlways,
                    Choice::Decline => ConfirmChoice::Decline,
                },
            },
        });
    }

    fn detach(&self) {
        self.link.detach();
    }

    /// The source is resolved against the daemon's tree on a management
    /// connection of the client's own (on a thread: it may take a moment,
    /// or an SSH prompt); the move itself goes on the attachment, into
    /// this session, and the daemon decides whether it may.
    fn bring_here(&self, source: MoveSource, confirmed: bool) -> Result<(), String> {
        if let Some(why) = self.moves_refused() {
            return Err(why);
        }
        let (Some(reach), Some(waker)) = (self.reach.clone(), self.waker.clone()) else {
            return Err(crabitty_tui::app::link::NO_MOVES.to_owned());
        };
        let own = self.link.info().name;
        let out = self.resolved.clone();
        std::thread::Builder::new()
            .name("bring-here".into())
            .spawn(move || {
                let what = reach
                    .open()
                    .and_then(|mut c| c.tree(false))
                    .map_err(|e| message_for(&e))
                    .and_then(|t| match t {
                        TreeAnswer::Tree(sessions, _) => resolve_bring(&sessions, &source, &own),
                        TreeAnswer::Flat(_) => Err(move_in_older()),
                    });
                out.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(Resolved {
                        what,
                        confirmed,
                        into: None,
                        away: false,
                    });
                waker.wake();
            })
            .map(|_| ())
            .map_err(|e| format!("The request could not be started: {e}."))
    }

    fn pane_moves(&self) -> bool {
        self.link.pane_moves()
    }

    /// The session is found by its name on a management connection of the
    /// client's own (on a thread); the move itself goes on the attachment,
    /// with the daemon's ids, and the daemon decides whether it may.
    fn move_to(&self, session: &str, what: MoveOut, confirmed: bool) -> Result<(), String> {
        if let Some(why) = self.moves_refused() {
            return Err(why);
        }
        let me = self
            .link
            .daemon_session()
            .ok_or_else(|| NOT_CONNECTED.to_owned())?;
        let what = match what {
            MoveOut::Session => MoveWhat::Session(me),
            MoveOut::Tab(t) => MoveWhat::Tab {
                session: me,
                tab: self
                    .link
                    .daemon_tab(t)
                    .ok_or_else(|| MOVE_GONE.to_owned())?,
            },
            MoveOut::Pane(p) => {
                if !self.link.pane_moves() {
                    return Err(crabitty_core::session::pane_moves_older());
                }
                MoveWhat::PaneAsTab {
                    session: me,
                    pane: self
                        .link
                        .daemon_pane(p)
                        .ok_or_else(|| MOVE_GONE.to_owned())?,
                }
            }
        };
        let (Some(reach), Some(waker)) = (self.reach.clone(), self.waker.clone()) else {
            return Err(crabitty_tui::app::link::NO_MOVES.to_owned());
        };
        let name = session.to_owned();
        let out = self.resolved.clone();
        std::thread::Builder::new()
            .name("move-to".into())
            .spawn(move || {
                let into = reach
                    .open()
                    .and_then(|mut c| c.summaries())
                    .map_err(|e| message_for(&e))
                    .and_then(|list| {
                        list.iter()
                            .find(|s| s.info.name == name && !s.info.dormant)
                            .map(|s| s.info.id)
                            .ok_or_else(|| format!("No running session is named '{name}'."))
                    });
                let r = match into {
                    Ok(id) => Resolved {
                        what: Ok(what),
                        confirmed,
                        into: Some(id),
                        away: true,
                    },
                    Err(why) => Resolved {
                        what: Err(why),
                        confirmed,
                        into: None,
                        away: true,
                    },
                };
                out.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(r);
                waker.wake();
            })
            .map(|_| ())
            .map_err(|e| format!("The request could not be started: {e}."))
    }

    fn detach_pane(&self, pane: PaneId, name: Option<String>) -> Result<(), String> {
        if let Some(why) = self.moves_refused() {
            return Err(why);
        }
        // Named after its program when that name is free, else the next
        // free name after it.
        let call = self
            .link
            .break_pane(pane, name.as_deref(), true)
            .map_err(refused)?;
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(call, MoveCall::Pane);
        Ok(())
    }

    fn detach_tab(&self, tab: crabitty_core::layout::TabId, stem: &str) -> Result<(), String> {
        if self.guest_of.is_some() {
            return Err(GUEST_MOVES.to_owned());
        }
        if self.link.info().tmux {
            return Err(TMUX_MOVES.to_owned());
        }
        if self.link.break_tab(tab, stem) {
            Ok(())
        } else {
            Err(NO_TAB_BREAK.to_owned())
        }
    }

    fn stats_subscribe(&self, spec: StatsSpec) -> Result<(), CallRefused> {
        self.link.stats_subscribe(spec)
    }

    fn stats_unsubscribe(&self) {
        self.link.stats_unsubscribe();
    }

    /// The running sessions with their programs, from the daemon's tree on
    /// a management connection of the client's own.
    fn end_all_list(&self) -> Result<(), String> {
        if self.guest_of.is_some() || self.link.info().tmux {
            return Err(crabitty_tui::app::link::NO_END_ALL.to_owned());
        }
        self.on_daemon(
            "end-all-list",
            crabitty_tui::app::link::NO_END_ALL,
            |conn| {
                Update::EndAllList(conn.and_then(|mut c| {
                    c.summaries()
                        .map(|list| {
                            list.into_iter()
                                .map(|s| EndAllEntry {
                                    name: s.info.name,
                                    programs: s.programs,
                                })
                                .collect()
                        })
                        .map_err(|e| message_for(&e))
                }))
            },
        )
    }

    /// Every running session of the daemon ended on a management
    /// connection of the client's own (`Connection::end_all`: each by its
    /// id, then the list again for sessions started meanwhile, which are
    /// left running).
    fn end_all(&self) -> Result<(), String> {
        if self.guest_of.is_some() || self.link.info().tmux {
            return Err(crabitty_tui::app::link::NO_END_ALL.to_owned());
        }
        self.on_daemon("end-all", crabitty_tui::app::link::NO_END_ALL, |conn| {
            Update::EndAllDone(conn.and_then(|mut c| {
                c.end_all()
                    .map(|r| EndAllReport {
                        ended: r.ended.into_iter().map(|s| s.name).collect(),
                        refused: r
                            .refused
                            .into_iter()
                            .map(|(s, why)| (s.name, why))
                            .collect(),
                        appeared: r.appeared.into_iter().map(|s| s.name).collect(),
                    })
                    .map_err(|e| message_for(&e))
            }))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crabitty_core::layout::{Axis, Direction, TabId};
    use crabitty_core::session::{ChannelId, ConnectionState, LayoutView};
    use crabitty_core::session_layout::SessionLayout;
    use std::sync::Mutex;

    fn os(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    /// `attach -D NAME [--via]` (supporter-services 16; J3): the target
    /// comes from the known-daemons file by name.
    #[test]
    fn a_paired_daemon_is_found_by_name_with_its_paths() {
        use crabitty_core::launch::PairedVia;
        use crabitty_session_proto::msg::DialTarget;
        let dir = crabitty_sessiond::testing::private_root().expect("dir");
        let key = crabitty_crypto::Identity::generate().unwrap().public();
        let store = crabitty_sessiond::dial::KnownStore::new(dir.clone());
        let entry = |name: &str, key: crabitty_crypto::PublicKey, e: Vec<String>, b| {
            crabitty_pairing::KnownDaemon {
                key,
                next_key: None,
                name: name.into(),
                endpoints: e,
                broker: b,
                role: crabitty_pairing::Role::ReadWrite,
                notify_epoch: 1,
                key_changed: None,
                device_key: None,
            }
        };
        store
            .add(entry(
                "build",
                key.clone(),
                vec!["100.64.0.7:7420".into()],
                Some(("https://broker.example/v1".into(), [5; 16])),
            ))
            .unwrap()
            .unwrap();
        let other = crabitty_crypto::Identity::generate().unwrap().public();
        store
            .add(entry("phone-only", other, Vec::new(), None))
            .unwrap()
            .unwrap();
        match paired_target(&dir, "build", None).unwrap() {
            DialTarget::Tls { addr, daemon_key } => {
                assert_eq!(addr, "100.64.0.7:7420");
                assert_eq!(daemon_key, key.sec1().to_vec());
            }
            other => panic!("{other:?}"),
        }
        match paired_target(&dir, "build", Some(PairedVia::Hosted)).unwrap() {
            DialTarget::Broker {
                routing_id, ticket, ..
            } => {
                assert_eq!(routing_id, [5; 16]);
                assert!(ticket.is_empty(), "the stored ticket is used");
            }
            other => panic!("{other:?}"),
        }
        assert!(paired_target(&dir, "nobody", None).is_err());
        assert!(paired_target(&dir, "phone-only", None).is_err());
        assert!(paired_target(&dir, "phone-only", Some(PairedVia::Direct)).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn words_parse_as_the_launcher_parses_them() {
        match command(&os(&[
            "attach",
            "-t",
            "work",
            "-H",
            "box",
            "-r",
            "--independent",
            "-d",
        ]))
        .unwrap()
        {
            SessionCommand::Attach(a) => {
                assert_eq!(a.target.as_deref(), Some("work"));
                assert_eq!(a.host.as_deref(), Some("box"));
                assert!(a.read_only && a.independent && a.detach_others && !a.window);
            }
            other => panic!("{other:?}"),
        }
        match command(&os(&["new", "-s", "x", "-c", "/tmp", "--", "top", "-d"])).unwrap() {
            SessionCommand::New(n) => {
                assert_eq!(n.name.as_deref(), Some("x"));
                assert_eq!(n.command, os(&["top", "-d"]));
                assert!(!n.detached);
            }
            other => panic!("{other:?}"),
        }
        for bad in [
            &["attach", "-t"][..],
            &["attach", "--bogus"],
            &["attach", "--window"],
            &["new", "-d"],
            &["new", "--window"],
            &["attach", "-H", "-oProxyCommand=x"],
            &["ls"],
            &[],
        ] {
            assert!(command(&os(bad)).is_err(), "{bad:?}");
        }
        // A fixed size and the end of panes are for `new -d` only.
        for bad in [
            &["new", "--size", "80x24"][..],
            &["new", "-s", "x", "--on-exit", "hold"],
        ] {
            assert_eq!(
                command(&os(bad)).err().as_deref(),
                Some(ATTACHING_NEW_OPTIONS),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn tmux_attach_runs_in_the_client_and_a_local_server_is_refused() {
        assert!(matches!(
            command(&os(&["tmux", "attach", "-H", "box", "-t", "work"])),
            Ok(SessionCommand::TmuxAttach { window: false, .. })
        ));
        assert!(command(&os(&["tmux", "attach", "--window"])).is_err());
        struct NoWake;
        impl Waker for NoWake {
            fn wake(&self) {}
        }
        let (broker, _rx) = crabitty_tui::app::prompt::prompt_channel(Arc::new(NoWake));
        let cfg = crabitty_config::Config::default();
        let Err((code, m)) = attach_tmux(None, Some("work"), &cfg, &broker, Arc::new(NoWake))
        else {
            panic!("a local tmux server is refused");
        };
        assert_eq!(code, exit_code::USAGE);
        // The commands it suggests are ones that work (`attach SESSION`
        // without `-t` and the `tmux:` prefix did not).
        let bin = crabitty_brand::BINARY_NAME;
        assert!(m.contains(&format!("`{bin} tmux adopt -t NAME`")), "{m}");
        assert!(m.contains(&format!("`{bin} attach -t tmux:NAME`")), "{m}");
        assert!(matches!(
            parse_session_command(&os(&["tmux", "adopt", "-t", "NAME"])),
            Some(Ok(SessionCommand::TmuxAdopt { session: Some(s) })) if s == "NAME"
        ));
        assert!(command(&os(&["attach", "-t", "tmux:NAME"])).is_ok());
        // A bad alias is refused before any `ssh` runs.
        let Err((code, _)) = attach_tmux(Some("-oProxy=x"), None, &cfg, &broker, Arc::new(NoWake))
        else {
            panic!("a bad alias is refused");
        };
        assert_eq!(code, exit_code::USAGE);
    }

    #[test]
    fn exit_statuses_are_spec_8_4s() {
        assert_eq!(exit_status(&Exit::Detached, None), exit_code::SUCCESS);
        assert_eq!(exit_status(&Exit::SessionEnded(Some(7)), None), 7);
        assert_eq!(exit_status(&Exit::SessionEnded(None), None), 0);
        assert_eq!(
            exit_status(&Exit::Failed("x".into()), Some(exit_code::NO_SESSION)),
            exit_code::NO_SESSION
        );
        assert_eq!(
            exit_status(&Exit::Failed("x".into()), None),
            exit_code::FAILURE
        );
        assert_eq!(
            exit_status(&Exit::Closed("kicked".into()), None),
            exit_code::FAILURE
        );
        // Brought into another session, or every session ended on purpose:
        // not a failure.
        assert_eq!(
            exit_status(&Exit::Away("elsewhere".into()), None),
            exit_code::SUCCESS
        );
    }

    #[test]
    fn the_picker_switches_with_the_same_host_and_role() {
        let SessionCommand::Attach(a) = switch_to(
            &command(&os(&["attach", "-H", "box", "-r", "-d", "--nested"])).unwrap(),
            "other",
        ) else {
            panic!()
        };
        assert_eq!(a.target.as_deref(), Some("other"));
        assert_eq!(a.host.as_deref(), Some("box"));
        assert!(a.read_only && a.nested && !a.detach_others);
    }

    fn info(name: &str, id: u64, last: u64, dormant: bool) -> SessionInfo {
        SessionInfo {
            id: ids::SessionId(id),
            name: name.into(),
            tabs: 1,
            panes: 1,
            cols: 80,
            rows: 24,
            policy: crabitty_session_proto::intent::SizePolicy::Smallest,
            clients: 0,
            created_ms: 0,
            last_attached_ms: Some(last),
            dormant,
            tmux: false,
            last_active_ms: None,
            running: false,
        }
    }

    #[test]
    fn every_command_maps_to_its_intent() {
        let p = PaneId(5);
        let t = TabId(6);
        let cases = vec![
            (Cmd::NewTab, Intent::NewTab(Launch::default())),
            (
                Cmd::Split {
                    pane: p,
                    axis: Axis::Horizontal,
                },
                Intent::Split {
                    pane: ids::PaneId(5),
                    axis: WAxis::Horizontal,
                    launch: Launch::default(),
                },
            ),
            (
                Cmd::FocusDirection { dir: Direction::Up },
                Intent::FocusDirection { dir: Dir::Up },
            ),
            (
                Cmd::RestoreParked {
                    pane: p,
                    how: RestoreHow::Tab,
                },
                Intent::RestoreParked {
                    selector: TaskSelector::Pane(ids::PaneId(5)),
                    how: WRestoreHow::Tab,
                },
            ),
            (
                Cmd::Park { pane: p },
                Intent::Park {
                    pane: ids::PaneId(5),
                    reason: ParkReason::User,
                },
            ),
            (
                Cmd::CloseTab {
                    tab: t,
                    confirmed: true,
                },
                Intent::CloseTab {
                    tab: ids::TabId(6),
                    confirmed: true,
                },
            ),
            (
                Cmd::DragDivider {
                    tab: t,
                    path: vec![true],
                    pos: 9,
                },
                Intent::DragDivider {
                    tab: ids::TabId(6),
                    path: vec![true],
                    pos: 9,
                },
            ),
        ];
        for (c, want) in cases {
            assert_eq!(intent(c), want);
        }
    }

    #[derive(Default)]
    struct Rec {
        intents: Vec<Intent>,
        updates: Vec<SessionUpdate>,
        answers: Vec<ClientAnswer>,
        detached: bool,
        features: u64,
        breaks: Vec<(PaneId, Option<String>, bool)>,
    }

    struct FakeSession(Arc<Mutex<Rec>>);

    impl SessionLink for FakeSession {
        fn info(&self) -> SessionInfoView {
            SessionInfoView {
                name: "s".into(),
                host: "h".into(),
                alias: None,
                role: Role::ReadWrite,
                view: ViewMode::Follow,
                state: ConnectionState::Connecting,
                tmux: false,
            }
        }
        fn send_intent(&self, i: Intent) -> IntentId {
            let mut r = self.0.lock().unwrap();
            r.intents.push(i);
            IntentId(r.intents.len() as u64)
        }
        fn take_updates(&self) -> Vec<SessionUpdate> {
            std::mem::take(&mut self.0.lock().unwrap().updates)
        }
        fn report_area(&self, _: u16, _: u16, _: (u16, u16)) {}
        fn presence(&self, _: Presence) {}
        fn answer(&self, a: ClientAnswer) {
            self.0.lock().unwrap().answers.push(a);
        }
        fn set_view(&self, _: ViewMode) {}
        fn open_channel(&self, _: &str, _: &str) -> Result<ChannelId, String> {
            Err("no".into())
        }
        fn channel_send(&self, _: ChannelId, _: Vec<u8>) {}
        fn detach(&self) {
            self.0.lock().unwrap().detached = true;
        }
        fn features(&self) -> u64 {
            self.0.lock().unwrap().features
        }
        fn break_pane(
            &self,
            pane: PaneId,
            name: Option<&str>,
            free_name: bool,
        ) -> Result<u32, CallRefused> {
            let mut r = self.0.lock().unwrap();
            if r.features & crabitty_session_proto::features::MOVE_IN == 0 {
                return Err(CallRefused::Unsupported);
            }
            r.breaks.push((pane, name.map(str::to_owned), free_name));
            Ok(7)
        }
    }

    /// A window instance that finds the client in one of its windows, or
    /// does not, and records what it was asked to show.
    struct Desk {
        inside: bool,
        opened: Mutex<Vec<crabitty_ipc::OpenSessionRequest>>,
    }

    impl crate::ctl::gui::Gui for Desk {
        fn windows(&self) -> Option<Vec<crabitty_ipc::WindowInfo>> {
            Some(Vec::new())
        }

        fn promote(&self, _: &crabitty_ipc::PromoteWindow) -> Result<String, String> {
            Err("not asked in this test".into())
        }

        fn inside(&self) -> bool {
            self.inside
        }

        fn open_session(&self, ask: &crabitty_ipc::OpenSessionRequest) -> Result<(), String> {
            self.opened.lock().unwrap().push(ask.clone());
            Ok(())
        }
    }

    /// Tells the test when the bridge woke the client's loop.
    struct Bell(std::sync::mpsc::Sender<()>);

    impl Waker for Bell {
        fn wake(&self) {
            let _ = self.0.send(());
        }
    }

    fn bridge_with(desk: &Arc<Desk>) -> (Bridge, std::sync::mpsc::Receiver<()>) {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut b = Bridge::new(Box::new(FakeSession(Arc::default())));
        b.door = Some(Door {
            gui: desk.clone(),
            read_only: true,
            independent: false,
            waker: Arc::new(Bell(tx)),
        });
        (b, rx)
    }

    fn woken(rx: &std::sync::mpsc::Receiver<()>) {
        rx.recv_timeout(std::time::Duration::from_secs(10))
            .expect("the bridge wakes the client's loop");
    }

    #[test]
    fn the_bridge_asks_the_window_instance_off_the_clients_thread() {
        let desk = Arc::new(Desk {
            inside: true,
            opened: Mutex::default(),
        });
        let (b, rx) = bridge_with(&desk);
        b.window_offer();
        woken(&rx);
        assert!(matches!(b.take_updates()[..], [Update::WindowOffer(true)]));
        b.open_window();
        woken(&rx);
        assert!(matches!(
            b.take_updates()[..],
            [Update::WindowOpened(Ok(()))]
        ));
        let opened = desk.opened.lock().unwrap();
        assert_eq!(opened.len(), 1);
        // The session by the name it has now, with the attach's role.
        assert_eq!(opened[0].session.as_deref(), Some("s"));
        assert!(opened[0].read_only && !opened[0].independent);
        assert!(opened[0].host.is_none() && !opened[0].new);
    }

    #[test]
    fn the_bridge_does_not_ask_for_a_window_the_instance_would_not_show() {
        let desk = Arc::new(Desk {
            inside: false,
            opened: Mutex::default(),
        });
        let (b, rx) = bridge_with(&desk);
        b.window_offer();
        woken(&rx);
        assert!(matches!(b.take_updates()[..], [Update::WindowOffer(false)]));
        b.open_window();
        woken(&rx);
        let u = b.take_updates();
        assert!(
            matches!(&u[..], [Update::WindowOpened(Err(why))] if *why == crate::ctl::gui::not_inside())
        );
        assert!(desk.opened.lock().unwrap().is_empty());
    }

    #[test]
    fn a_bridge_without_a_window_instance_offers_nothing() {
        // Over SSH, on a paired device and for a tmux server no instance
        // is asked: no offer arrives, and a request is answered at once.
        let b = Bridge::new(Box::new(FakeSession(Arc::default())));
        b.window_offer();
        assert!(b.take_updates().is_empty());
        b.open_window();
        let u = b.take_updates();
        assert!(matches!(&u[..], [Update::WindowOpened(Err(_))]), "{u:?}");
    }

    #[test]
    fn the_bridge_maps_updates_answers_and_detach() {
        let rec = Arc::new(Mutex::new(Rec::default()));
        let b = Bridge::new(Box::new(FakeSession(rec.clone())));
        b.early(Update::Notify {
            title: "warning".into(),
            body: "nested".into(),
        });
        assert_eq!(b.send(Cmd::ToggleTraySeen), IntentId(1));
        {
            let mut r = rec.lock().unwrap();
            r.updates.push(SessionUpdate::Layout(Box::new(LayoutView {
                name: "work".into(),
                layout: SessionLayout::new(PaneId(1), TabId(2)),
                rev: 1,
                facts: Vec::new(),
                daemon_now_ms: 5,
                received: std::time::Instant::now(),
            })));
            r.updates.push(SessionUpdate::Event("{}".into()));
            r.updates.push(SessionUpdate::IntentResult {
                id: IntentId(1),
                outcome: IntentOutcome::NeedsConfirm("sure?".into()),
            });
            r.updates.push(SessionUpdate::ClipboardWrite {
                pane: PaneId(1),
                kind: ClipboardKind::Primary,
                data: b"x".to_vec(),
            });
            r.updates.push(SessionUpdate::Sessions(vec![
                info("work", 1, 10, false),
                info("old", 2, 20, true),
            ]));
            r.updates.push(SessionUpdate::Ended { code: Some(3) });
        }
        let mut u = b.take_updates();
        assert!(matches!(u.remove(0), Update::Notify { body, .. } if body == "nested"));
        assert_eq!(u.len(), 5, "events are not the client's");
        assert!(
            matches!(&u[3], Update::Sessions(n) if *n == ["work"]),
            "dormant ones are not"
        );
        assert!(matches!(&u[4], Update::Ended(Some(3))));
        match &u[0] {
            Update::Layout {
                layout,
                daemon_now_ms,
                ..
            } => {
                assert_eq!(layout.name, "work");
                assert_eq!(layout.tabs.len(), 1);
                assert_eq!(layout.tabs[0].id, TabId(2));
                assert_eq!(layout.focused(), Some(PaneId(1)));
                assert_eq!(*daemon_now_ms, 5);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            &u[1],
            Update::IntentResult { outcome: Outcome::NeedsConfirm(t), .. } if t == "sure?"
        ));
        assert!(matches!(
            &u[2],
            Update::ClipboardWrite { primary: true, .. }
        ));
        b.answer(Answer::Confirm {
            id: 3,
            choice: Choice::AcceptAlways,
        });
        b.detach();
        let r = rec.lock().unwrap();
        assert_eq!(r.intents, vec![Intent::ToggleTraySeen]);
        assert_eq!(
            r.answers,
            vec![ClientAnswer::Confirm {
                id: 3,
                choice: ConfirmChoice::AcceptAlways
            }]
        );
        assert!(r.detached);
    }

    fn tree_pane(id: u64, focused: bool) -> crabitty_session_proto::overview::TreePane {
        crabitty_session_proto::overview::TreePane {
            pane: ids::PaneId(id),
            title: String::new(),
            cwd: None,
            program: String::new(),
            cols: 80,
            rows: 24,
            focused,
            running: None,
            exited: false,
            command_since_ms: None,
        }
    }

    fn tree_session(name: &str, id: u64, tabs: &[(u64, &[u64])]) -> TreeSession {
        TreeSession {
            info: info(name, id, id, false),
            tabs: tabs
                .iter()
                .enumerate()
                .map(
                    |(i, (tab, panes))| crabitty_session_proto::overview::TreeTab {
                        tab: ids::TabId(*tab),
                        name: None,
                        active: i == 0,
                        panes: panes
                            .iter()
                            .enumerate()
                            .map(|(j, p)| tree_pane(*p, j == 0))
                            .collect(),
                    },
                )
                .collect(),
            parked: Vec::new(),
        }
    }

    fn source(s: &str) -> MoveSource {
        crabitty_core::launch::control::parse_move_source("bring here", s).expect("source")
    }

    /// Broken, this shows the bring-here prompt resolving a name to the
    /// wrong session, tab or pane (something else would be moved), or
    /// sending a move of what is in this session already.
    #[test]
    fn a_bring_source_resolves_as_the_move_commands_resolve_theirs() {
        let tree = vec![
            tree_session("here", 1, &[(10, &[100])]),
            tree_session("logs", 2, &[(20, &[200, 201]), (21, &[210])]),
            tree_session("build", 3, &[(30, &[300])]),
        ];
        assert_eq!(
            resolve_bring(&tree, &source("logs"), "here"),
            Ok(MoveWhat::Session(ids::SessionId(2)))
        );
        // A unique prefix and an id name the session too.
        assert_eq!(
            resolve_bring(&tree, &source("bui"), "here"),
            Ok(MoveWhat::Session(ids::SessionId(3)))
        );
        assert_eq!(
            resolve_bring(&tree, &source("$3"), "here"),
            Ok(MoveWhat::Session(ids::SessionId(3)))
        );
        assert_eq!(
            resolve_bring(&tree, &source("logs:2"), "here"),
            Ok(MoveWhat::Tab {
                session: ids::SessionId(2),
                tab: ids::TabId(21)
            })
        );
        assert_eq!(
            resolve_bring(&tree, &source("%201"), "here"),
            Ok(MoveWhat::Pane {
                session: ids::SessionId(2),
                pane: ids::PaneId(201),
                beside: None,
                axis: None
            })
        );
        assert_eq!(
            resolve_bring(&tree, &source("logs:1.2"), "here"),
            Ok(MoveWhat::Pane {
                session: ids::SessionId(2),
                pane: ids::PaneId(201),
                beside: None,
                axis: None
            })
        );
        // What is here already, and what is not there at all.
        assert!(resolve_bring(&tree, &source("here"), "here").is_err());
        assert!(resolve_bring(&tree, &source(":1"), "here").is_err());
        assert!(resolve_bring(&tree, &source("%100"), "here").is_err());
        assert!(resolve_bring(&tree, &source("logs:9"), "here").is_err());
        assert!(resolve_bring(&tree, &source("%999"), "here").is_err());
        assert!(resolve_bring(&tree, &source("nothing"), "here").is_err());
    }

    /// Broken, this shows a pane that left answered as something else (or
    /// not at all), another client's move answered to this one, an older
    /// daemon asked anyway, or the figures and the merge lost on the way
    /// to the client.
    #[test]
    fn moves_are_answered_by_their_call_and_the_new_updates_reach_the_client() {
        let rec = Arc::new(Mutex::new(Rec::default()));
        let b = Bridge::new(Box::new(FakeSession(rec.clone())));
        // An older daemon: nothing is sent, and the sentence says why.
        assert_eq!(
            b.detach_pane(PaneId(4), Some("vim".into())),
            Err(move_in_older())
        );
        assert!(rec.lock().unwrap().breaks.is_empty());
        rec.lock().unwrap().features = crabitty_session_proto::features::MOVE_IN;
        assert_eq!(b.detach_pane(PaneId(4), Some("vim".into())), Ok(()));
        assert_eq!(
            rec.lock().unwrap().breaks,
            vec![(PaneId(4), Some("vim".to_owned()), true)]
        );
        // Without a way to reach the daemon, no source is resolved.
        assert!(b.bring_here(source("logs"), false).is_err());
        {
            let mut r = rec.lock().unwrap();
            r.updates.push(SessionUpdate::MovedIn {
                call: 99,
                outcome: MoveOutcome::NeedsConfirm("not ours".into()),
            });
            r.updates.push(SessionUpdate::MovedIn {
                call: 7,
                outcome: MoveOutcome::Done {
                    session: ids::SessionId(9),
                    name: "vim".into(),
                    tabs: vec![ids::TabId(1)],
                    panes: vec![ids::PaneId(4)],
                    source_ended: false,
                },
            });
            r.updates.push(SessionUpdate::HostStats(Box::default()));
            r.updates.push(SessionUpdate::Merged {
                into: ids::SessionId(5),
                into_name: "main".into(),
            });
        }
        let u = b.take_updates();
        assert_eq!(u.len(), 3, "{u:?}");
        assert!(matches!(
            &u[0],
            Update::PaneDetached(MoveAnswer::Done { name }) if name == "vim"
        ));
        assert!(matches!(&u[1], Update::HostStats(_)));
        assert!(matches!(&u[2], Update::Merged { into_name } if into_name == "main"));
        // Each call is answered once.
        rec.lock().unwrap().updates.push(SessionUpdate::MovedIn {
            call: 7,
            outcome: MoveOutcome::NeedsConfirm("again".into()),
        });
        assert!(b.take_updates().is_empty());
    }
}

#[cfg(test)]
mod history_tests {
    //! The History screen's reading in the session executable: its `audit`
    //! channel rides on the client's own attachment (a scripted session
    //! link whose channel a real `audit` server answers, over a log the
    //! audit log's own recorder wrote in a private folder), and the
    //! screen's questions reach the details of a command through it.

    use std::sync::mpsc::{Receiver, Sender};
    use std::time::{Duration, Instant};

    use crabitty_core::session::{
        ChannelCloseCause, ChannelId, ConnectionState, IntentId, Role, SessionInfoView, ViewMode,
    };
    use crabitty_core::shown_time::ShownZone;
    use crabitty_core::views::ViewStart;
    use crabitty_core::views::nav::{ViewEffect, ViewKey, ViewNav};
    use crabitty_history::host::open_kind;
    use crabitty_plugin_audit_log::proto::{self, ServeInfo, Server, ServerIo};
    use crabitty_plugin_audit_log::reader::{Ask, Reader, Ticket};
    use crabitty_plugin_audit_log::record::Body as RecordBody;
    use crabitty_plugin_rpc::hosts::ReachKind;
    use crabitty_plugin_rpc::remote::{
        ChannelEvent, ChannelOpened, ChannelPeer, ClientRole, CloseReason,
    };
    use crabitty_tui::app::history::{HistoryNews, HistorySources, NOT_OWNER};

    use super::*;

    /// What the scripted attachment saw, and its `audit` server.
    #[derive(Default)]
    struct Side {
        role: Option<Role>,
        /// Opens are refused with this sentence.
        refuse: Option<String>,
        opened: Vec<(String, String)>,
        sent: Vec<(u32, Vec<u8>)>,
        closed: Vec<u32>,
        updates: Vec<SessionUpdate>,
        next: u32,
        /// Answers `ping` with `pong`, then the plugin stops.
        echo: bool,
        server: Option<Served>,
    }

    /// The scripted daemon's `audit` server, its reader and what it says.
    type Served = (Server, Arc<Reader>, ServeInfo);

    struct AuditSession(Arc<Mutex<Side>>);

    /// The server's output as the attachment's channel updates.
    struct Io<'a> {
        reader: &'a Reader,
        info: &'a ServeInfo,
        out: &'a mut Vec<SessionUpdate>,
    }

    impl ServerIo for Io<'_> {
        fn send(&mut self, chan: u64, bytes: &[u8]) -> Result<(), bool> {
            self.out.push(SessionUpdate::ChannelData {
                chan: ChannelId(chan as u32),
                bytes: bytes.to_vec(),
            });
            Ok(())
        }
        fn close(&mut self, chan: u64) {
            self.out.push(SessionUpdate::ChannelClosed {
                chan: ChannelId(chan as u32),
                cause: ChannelCloseCause::Normal,
                reason: "closed".into(),
            });
        }
        fn ask(&mut self, t: Ticket, a: Ask) {
            self.reader.ask(t, a);
        }
        fn cancel(&mut self, t: Ticket) -> bool {
            self.reader.cancel(t)
        }
        fn access(&mut self, _: &RecordBody) {}
        fn info(&mut self) -> ServeInfo {
            self.info.clone()
        }
    }

    fn with_server(s: &mut Side, f: impl FnOnce(&mut Server, &mut dyn ServerIo)) {
        let mut out = Vec::new();
        if let Some((server, reader, info)) = &mut s.server {
            let mut io = Io {
                reader,
                info,
                out: &mut out,
            };
            f(server, &mut io);
        }
        s.updates.extend(out);
    }

    impl SessionLink for AuditSession {
        fn info(&self) -> SessionInfoView {
            SessionInfoView {
                name: "work".into(),
                host: "box".into(),
                alias: None,
                role: self.0.lock().unwrap().role.unwrap_or(Role::ReadWrite),
                view: ViewMode::Follow,
                state: ConnectionState::Connecting,
                tmux: false,
            }
        }
        fn send_intent(&self, _: Intent) -> IntentId {
            IntentId(1)
        }
        fn take_updates(&self) -> Vec<SessionUpdate> {
            let mut s = self.0.lock().unwrap();
            // The reader's answers go out as the daemon's plugin sends them.
            let answers = match &s.server {
                Some((_, r, _)) => r.take(),
                None => Vec::new(),
            };
            with_server(&mut s, |server, io| {
                for (t, a) in answers {
                    if t & proto::SERVER_TICKET != 0 {
                        server.on_answer(t, a);
                    }
                }
                server.flush(io);
            });
            std::mem::take(&mut s.updates)
        }
        fn report_area(&self, _: u16, _: u16, _: (u16, u16)) {}
        fn presence(&self, _: Presence) {}
        fn answer(&self, _: ClientAnswer) {}
        fn set_view(&self, _: ViewMode) {}
        fn open_channel(&self, plugin: &str, name: &str) -> Result<ChannelId, String> {
            let mut s = self.0.lock().unwrap();
            s.opened.push((plugin.to_owned(), name.to_owned()));
            s.next += 1;
            let c = ChannelId(s.next);
            if let Some(why) = s.refuse.clone() {
                s.updates.push(SessionUpdate::ChannelClosed {
                    chan: c,
                    cause: ChannelCloseCause::Refused,
                    reason: why,
                });
                return Ok(c);
            }
            let chan = u64::from(c.0);
            with_server(&mut s, |server, io| {
                server.on_peer(ChannelPeer { chan, admin: true });
                server.on_event(
                    io,
                    ChannelEvent::Opened(ChannelOpened {
                        chan,
                        client: 1,
                        role: ClientRole::ReadWrite,
                        name: proto::CHANNEL.to_owned(),
                    }),
                );
            });
            s.updates.insert(0, SessionUpdate::ChannelOpened(c));
            Ok(c)
        }
        fn channel_send(&self, c: ChannelId, bytes: Vec<u8>) {
            let mut s = self.0.lock().unwrap();
            s.sent.push((c.0, bytes.clone()));
            if s.echo && bytes == b"ping" {
                s.updates.push(SessionUpdate::ChannelData {
                    chan: c,
                    bytes: b"pong".to_vec(),
                });
                s.updates.push(SessionUpdate::ChannelClosed {
                    chan: c,
                    cause: ChannelCloseCause::PluginGone,
                    reason: "the plugin stopped".into(),
                });
                return;
            }
            with_server(&mut s, |server, io| {
                server.on_event(io, ChannelEvent::Data(u64::from(c.0), bytes));
                server.flush(io);
            });
        }
        fn close_channel(&self, c: ChannelId) {
            let mut s = self.0.lock().unwrap();
            s.closed.push(c.0);
            with_server(&mut s, |server, io| {
                server.on_event(
                    io,
                    ChannelEvent::Closed(u64::from(c.0), CloseReason::Normal),
                );
            });
        }
        fn detach(&self) {}
    }

    struct NoWake;
    impl Waker for NoWake {
        fn wake(&self) {}
    }

    fn bridge(side: &Arc<Mutex<Side>>) -> Bridge {
        let b = Bridge::new(Box::new(AuditSession(side.clone())));
        *hub_lock(&b.hub.waker) = Some(Arc::new(NoWake));
        b
    }

    /// Runs the client's thread (`take_updates`) until `f` is done.
    fn on_client_thread<T: Send + 'static>(
        b: &Bridge,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let worker = std::thread::spawn(f);
        let end = Instant::now() + Duration::from_secs(30);
        while !worker.is_finished() {
            assert!(Instant::now() < end, "the reading's thread did not end");
            let _ = b.take_updates();
            std::thread::sleep(Duration::from_millis(2));
        }
        let _ = b.take_updates();
        worker.join().expect("the thread")
    }

    #[test]
    fn the_screens_channel_rides_on_the_attachment_and_says_how_it_ended() {
        // Broken, the History screen would open a connection of its own
        // (asking for a password again over ssh), its messages would not
        // pass, or why its channel ended would read as another kind (a
        // stopped plugin as "offline", a refusal as "other").
        let side = Arc::new(Mutex::new(Side {
            echo: true,
            ..Side::default()
        }));
        let b = bridge(&side);
        let hub = b.hub.clone();
        let got = on_client_thread(&b, move || {
            let mut p = hub.open(Duration::from_secs(5)).expect("opened");
            p.send(b"ping").expect("sent");
            let reply = p.recv(Duration::from_secs(5)).expect("a reply");
            let end = loop {
                match p.recv(Duration::from_secs(5)) {
                    Ok(Some(_)) => {}
                    Ok(None) => panic!("the end never came"),
                    Err(e) => break e,
                }
            };
            (reply, crabitty_history::host::close_cause(&end))
        });
        assert_eq!(got.0.as_deref(), Some(&b"pong"[..]));
        assert_eq!(got.1, ChannelCloseCause::PluginGone);
        {
            let s = side.lock().unwrap();
            assert_eq!(
                s.opened,
                vec![(
                    crabitty_plugin_audit_log::remote::PLUGIN_ID.to_owned(),
                    proto::CHANNEL.to_owned()
                )]
            );
            assert_eq!(s.sent, vec![(1, b"ping".to_vec())]);
            assert!(s.closed.is_empty(), "the daemon closed it already");
        }
        // A refusal by the daemon reads as the window reads it.
        side.lock().unwrap().refuse = Some("plugins are not running".into());
        let hub = b.hub.clone();
        let kind = on_client_thread(&b, move || {
            let e = hub.open(Duration::from_secs(5)).err().expect("refused");
            open_kind(&e)
        });
        assert_eq!(kind, ReachKind::NoPlugin);
        // A channel let go closes on the attachment.
        side.lock().unwrap().refuse = None;
        side.lock().unwrap().echo = false;
        let hub = b.hub.clone();
        on_client_thread(&b, move || {
            let p = hub.open(Duration::from_secs(5)).expect("opened");
            drop(p);
        });
        assert_eq!(side.lock().unwrap().closed, vec![3]);
    }

    #[test]
    fn the_audit_log_is_refused_where_it_is_not_the_owners() {
        // Broken, another account's session, a watching attachment or a
        // paired device would get a reading of this account's audit log.
        let side = Arc::new(Mutex::new(Side::default()));
        let mut b = bridge(&side);
        // No place: a paired device, a tmux server.
        assert_eq!(b.history().err().as_deref(), Some(NOT_OWNER));
        b.history_place = Some(HistoryPlace::new(true, &crabitty_config::Config::default()));
        b.guest_of = Some("dana".into());
        assert_eq!(b.history().err().as_deref(), Some(NOT_OWNER));
        b.guest_of = None;
        side.lock().unwrap().role = Some(Role::ReadOnly);
        assert_eq!(b.history().err().as_deref(), Some(NOT_OWNER));
        assert!(side.lock().unwrap().opened.is_empty());
    }

    /// Writes `commands` (line, output) into the data folder `data` as an
    /// instance writes its log, with the audit log's own recorder.
    fn write_log(data: &std::path::Path, commands: &[(&str, &[u8])]) {
        use crabitty_plugin_audit_log::chain::Signer;
        use crabitty_plugin_audit_log::clock::SystemClock;
        use crabitty_plugin_audit_log::folder;
        use crabitty_plugin_audit_log::keys::KeyState;
        use crabitty_plugin_audit_log::log::{AuditLog, LogConfig};
        use crabitty_plugin_audit_log::outstore::{self, OutStore};
        use crabitty_plugin_audit_log::record::{self, body2};
        use crabitty_plugin_audit_log::recorder::Recorder;
        use crabitty_plugin_audit_log::settings::Settings;
        use crabitty_plugin_audit_log::store::{DirStore, MemStore};
        use crabitty_plugin_rpc::capture::{
            CaptureEvent, CommandBegin, CommandEnd, EndState, OutputData,
        };
        let run = "00000000000000cc";
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        std::fs::create_dir_all(data).unwrap();
        let opened = folder::open(data, run, now).unwrap();
        let signer = Signer::from_seed(&[7; 32]);
        let cfg = LogConfig {
            version: record::V2,
            ..LogConfig::default()
        };
        let (log, recovery) = AuditLog::open_with(
            Box::new(opened.store),
            Box::new(SystemClock::default()),
            cfg,
            Some(signer.clone()),
            &opened.link,
        )
        .unwrap();
        let mut r = Recorder::new(
            log,
            Box::new(MemStore::new()),
            Box::new(SystemClock::default()),
            Settings::default(),
        );
        r.set_identity(body2::Identity {
            run: run.into(),
            host_kind: "sessiond".into(),
            instance: opened.instance.as_str().into(),
            ..Default::default()
        });
        r.start("1.6.0", &recovery, &KeyState::Loaded(signer));
        let out_dir = data.join(outstore::folder_for(&opened.chain));
        let id = r.log.chain_id().unwrap().to_owned();
        let out = OutStore::open(
            Box::new(DirStore::new(&out_dir).unwrap()),
            Box::new(DirStore::new(out_dir.join(outstore::SPOOL)).unwrap()),
            &id,
        )
        .unwrap();
        r.attach_output(out, None, Some("test".into()));
        r.set_capture_active(true);
        for (i, (line, output)) in commands.iter().enumerate() {
            let capture = i as u64 + 1;
            let batch = vec![
                CaptureEvent::Begin(Box::new(CommandBegin {
                    capture,
                    run: run.into(),
                    pane: 3,
                    tab: 1,
                    window: 1,
                    cmd: capture,
                    command: Some((*line).into()),
                    cwd: Some("/srv/app".into()),
                    started: now + capture,
                    cols: 80,
                    rows: 24,
                    ..CommandBegin::default()
                })),
                CaptureEvent::Data(OutputData {
                    capture,
                    pane: 3,
                    ms: 1,
                    bytes: output.to_vec(),
                }),
                CaptureEvent::End(CommandEnd {
                    capture,
                    pane: 3,
                    state: EndState::Finished,
                    exit: Some(0),
                    finished: now + capture + 1,
                    total_bytes: output.len() as u64,
                    typed_by: vec![],
                }),
            ];
            let _ = r.on_capture(&batch);
        }
        r.end("1.6.0", false).unwrap();
        drop(opened.lock);
    }

    /// The screen's side: its navigation, asking the reading.
    struct Screen {
        nav: ViewNav,
        tx: Sender<ToReader>,
        news: Arc<Mutex<Vec<HistoryNews>>>,
        sources: Vec<HistorySources>,
    }

    impl Screen {
        fn apply(&mut self, fx: Vec<ViewEffect>) {
            for e in fx {
                if let ViewEffect::Ask { id, request, .. } = e {
                    let prepare = self.nav.preparer(id);
                    let _ = self.tx.send(ToReader::Ask {
                        id,
                        request,
                        prepare,
                    });
                }
            }
        }

        /// Takes the reading's news on the client's thread until `done`.
        fn until(&mut self, b: &Bridge, what: &str, done: impl Fn(&ViewNav) -> bool) {
            let end = Instant::now() + Duration::from_secs(60);
            loop {
                let _ = b.take_updates();
                let news = std::mem::take(&mut *hub_lock(&self.news));
                for n in news {
                    match n {
                        HistoryNews::Answer { id, answer } => {
                            let fx = self.nav.answer_prepared(id, *answer);
                            self.apply(fx);
                        }
                        HistoryNews::Invalidate(source) => {
                            let fx = self.nav.invalidate(source.as_deref());
                            self.apply(fx);
                        }
                        HistoryNews::Sources(s) => self.sources.push(s),
                        HistoryNews::Failed(why) => panic!("{why}"),
                        HistoryNews::Open(_) | HistoryNews::Switches { .. } => {}
                    }
                }
                if done(&self.nav) {
                    return;
                }
                assert!(
                    Instant::now() < end,
                    "{what} never came: {:?} {:?}",
                    self.nav.status(),
                    self.nav
                        .hits_shown()
                        .map(|h| h.iter().map(|h| h.title.clone()).collect::<Vec<_>>())
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    #[test]
    fn a_query_then_enter_then_enter_reaches_a_commands_details_over_the_attachment() {
        // Broken, the History screen of the client would not reach the
        // session daemon's audit log over its own attachment, or the path
        // from a search to a command's play-by-play and its details would
        // not work as in a window's History tab.
        let root = crabitty_sessiond::testing::private_root().expect("a private folder");
        let served = root.join("served");
        write_log(
            &served,
            &[
                ("cargo build", b"built\r\n"),
                ("make test-marker", b"ok\r\n"),
            ],
        );
        let log = crabitty_history::offline::OfflineLog::open(&served, None)
            .expect("read")
            .expect("a log");
        let side = Arc::new(Mutex::new(Side {
            server: Some((Server::new(), log.reader.clone(), log.serve_info())),
            ..Side::default()
        }));
        let b = bridge(&side);
        let hub = b.hub.clone();
        let open: crabitty_history::host::OpenPipe =
            Arc::new(move |within: Duration| hub.open(within));
        // An empty data folder of its own: no windows' log, no marked
        // computers, no key pins of the person's.
        let data_root = root.join("data");
        std::fs::create_dir_all(&data_root).unwrap();
        let opts = crabitty_history::sources::ReadingOptions {
            data_root: Some(data_root),
            service: crabitty_history::sources::Service::Custom {
                open,
                machine: Some("box".into()),
            },
            ..crabitty_history::sources::ReadingOptions::default()
        };
        let (tx, rx): (Sender<ToReader>, Receiver<ToReader>) = std::sync::mpsc::channel();
        let news = Arc::new(Mutex::new(Vec::new()));
        let out = news.clone();
        let sources = HistorySources {
            sessions_on: "box".into(),
            windows: false,
            here: "box".into(),
            marked: 0,
        };
        let reading = std::thread::spawn(move || {
            reading::run(opts, sources, rx, out, Arc::new(NoWake));
        });
        let (nav, fx) = ViewNav::new(
            ViewStart::Search("test-marker".into()),
            ShownZone::machine(),
            80,
        );
        let mut screen = Screen {
            nav,
            tx,
            news,
            sources: Vec::new(),
        };
        screen.apply(fx);
        screen.until(&b, "the command among the hits", |nav| {
            nav.hits_shown()
                .is_some_and(|h| h.iter().any(|h| h.title.contains("make test-marker")))
        });
        assert!(
            screen.sources.iter().any(|s| s.sessions_on == "box"),
            "the logs are named"
        );
        // The first hit says what is searched; the command, the first
        // result, is selected below it, so Enter opens its pane's
        // play-by-play at once.
        assert_eq!(
            screen.nav.hits_shown().unwrap()[0].source,
            crabitty_plugin_audit_log::history::SCOPE
        );
        assert!(
            screen
                .nav
                .selected_hit()
                .is_some_and(|h| h.title.contains("make test-marker")),
            "{:?}",
            screen.nav.selected_hit()
        );
        let fx = screen.nav.key(ViewKey::Enter);
        screen.apply(fx);
        screen.until(&b, "the play-by-play", |nav| {
            nav.page().is_some_and(|p| {
                p.ids()
                    .filter_map(|id| p.block(id))
                    .any(|bl| bl.command.contains("make test-marker"))
            })
        });
        // Enter again: the command's details.
        let fx = screen.nav.key(ViewKey::Enter);
        screen.apply(fx);
        screen.until(&b, "the details", |nav| {
            nav.details()
                .is_some_and(|d| d.title.contains("make test-marker"))
        });
        let d = screen.nav.details().unwrap();
        assert!(
            d.actions
                .iter()
                .all(|(id, _)| id != "signin" && id != "accept"),
            "{:?}",
            d.actions
        );
        // The screen closes: the reading ends and lets its channel go.
        drop(screen);
        let end = Instant::now() + Duration::from_secs(30);
        while !reading.is_finished() {
            assert!(Instant::now() < end, "the reading did not end");
            let _ = b.take_updates();
            std::thread::sleep(Duration::from_millis(5));
        }
        reading.join().unwrap();
        let _ = b.take_updates();
        let s = side.lock().unwrap();
        assert!(!s.opened.is_empty());
        assert!(
            s.opened
                .iter()
                .all(|(p, n)| p == crabitty_plugin_audit_log::remote::PLUGIN_ID
                    && n == proto::CHANNEL),
            "{:?}",
            s.opened
        );
        drop(s);
        let _ = std::fs::remove_dir_all(root);
    }
}
